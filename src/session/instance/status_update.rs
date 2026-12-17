//! Status polling: pane capture, hook reconciliation, and the transition
//! bookkeeping that decides what a row displays.

use super::*;

/// The rule [`Instance::detect_pane_now`] reports when the pane could not be captured.
pub(crate) const CAPTURE_FAILED_RULE: &str = "capture_failed";

/// The pane text to detect on: the fresh capture, else the caller's. `None` when neither
/// exists, so a failed capture decides nothing rather than reading as an empty screen.
fn detection_content<'a>(
    fresh: Option<&'a str>,
    reuse: Option<(&'a str, usize)>,
) -> Option<&'a str> {
    fresh.or(reuse.map(|(reused, _)| reused))
}

/// One capture of `pane` for a readiness read, `lines` deep.
fn readiness_capture(session: &tmux::Session, pane: &str, lines: usize) -> Option<String> {
    #[cfg(test)]
    if tmux::test_helpers::screen_capture_fails(pane) {
        return None;
    }
    session.try_capture_pane_in(pane, lines).ok()
}

/// The last `height` rows of `capture`, a `capture-pane` of the scrollback and the screen below it.
fn visible_rows(capture: &str, height: usize) -> &str {
    let body = capture.strip_suffix('\n').unwrap_or(capture);
    match body.rmatch_indices('\n').nth(height.saturating_sub(1)) {
        Some((at, _)) => &capture[at + 1..],
        None => capture,
    }
}

/// What ended a pane, as a sentence the remedy can follow: the adapter's diagnostic when it saw
/// one, else that the terminal ended.
fn ended_sentence(diagnostic: Option<&str>) -> String {
    match diagnostic {
        Some(line) if line.ends_with(['.', '!', '?', '…']) => line.to_string(),
        Some(line) => format!("{line}."),
        None => "The terminal ended.".to_string(),
    }
}

/// Capture the pane a live VT channel holds, else the tick's batched pane id. A failed capture
/// by id retries on the session's first pane, so a stale or moved id never reads as a blank
/// pane and a rejected channel pane is not picked again.
fn capture_for_status(
    session: &tmux::Session,
    metadata: Option<&tmux::PaneMetadata>,
    lines: usize,
) -> String {
    try_capture_for_status(session, metadata, lines).unwrap_or_default()
}

/// [`capture_for_status`], with a failed capture told apart from a blank pane.
fn try_capture_for_status(
    session: &tmux::Session,
    metadata: Option<&tmux::PaneMetadata>,
    lines: usize,
) -> Option<String> {
    let known = session
        .live_channel_pane(&tmux::TmuxCommandDeadline::new())
        .or_else(|| {
            metadata
                .filter(|m| m.first_window && !m.pane_id.is_empty())
                .map(|m| m.pane_id.clone())
        });
    known
        .and_then(|pane_id| session.capture_pane_at(&pane_id, lines))
        .or_else(|| session.capture_first_pane(lines))
}

/// One read of the hook file, taken at `read_at`.
#[derive(Debug, Clone, Copy)]
struct HookRead {
    status: Status,
    modified: Option<std::time::SystemTime>,
    read_at: std::time::SystemTime,
}

impl HookRead {
    fn load(instance_id: &str) -> Option<Self> {
        let (status, modified) = crate::hooks::read_hook_observation(instance_id)?;
        Some(Self {
            status,
            modified,
            read_at: std::time::SystemTime::now(),
        })
    }

    fn observation(self) -> tmux::detect::HookObservation {
        tmux::detect::HookObservation {
            status: self.status,
            age: self
                .modified
                .and_then(|modified| self.read_at.duration_since(modified).ok()),
        }
    }

    fn stamp(self, detector: Option<usize>) -> Option<HookStamp> {
        Some(HookStamp {
            status: self.status,
            modified: self.modified?,
            read_at: self.read_at,
            detector,
        })
    }
}

/// Whether the hook evidence is unchanged since `last`: the same write, and no
/// manifest age bound crossed since it was read, under the same detector.
fn hook_reusable(
    hook: Option<HookRead>,
    last: Option<HookStamp>,
    detector: Option<usize>,
    bounds: impl IntoIterator<Item = std::time::Duration>,
) -> bool {
    let Some(hook) = hook else {
        return last.is_none();
    };
    let (Some(modified), Some(last)) = (hook.modified, last) else {
        return false;
    };
    last.detector == detector
        && last.status == hook.status
        && last.modified == modified
        && hook.read_at >= last.read_at
        && !bounds.into_iter().any(|bound| {
            let crossing = modified + bound;
            crossing > last.read_at && crossing <= hook.read_at
        })
}

/// Whether the screen and detector evidence allow reusing the last verdict.
fn skip_capture(
    activity: Option<i64>,
    last_activity: Option<i64>,
    last_capture_second: Option<i64>,
    hook_reusable: bool,
    pending: bool,
    observation: (Option<tmux::ObservationKey>, u64),
    last_observation: (Option<tmux::ObservationKey>, u64),
) -> bool {
    let Some(activity) = activity else {
        return false;
    };
    Some(activity) == last_activity
        && last_capture_second.is_some_and(|taken| taken > activity)
        && hook_reusable
        && !pending
        && observation == last_observation
}

/// How long a `running` hook write keeps its authority for an agent that is still on a hand-written
/// detector.
const LEGACY_RUNNING_HOOK_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(900);

impl Instance {
    // Local polling measures from finalization; the Daemon uses persisted pane birth.
    pub(crate) const STARTUP_GRACE_SECS: u64 = 3;

    /// Update status using pre-fetched pane metadata to avoid per-instance subprocess spawns.
    pub fn update_status_with_metadata(
        &mut self,
        metadata: Option<&tmux::PaneMetadata>,
        resolved_name: Option<&str>,
    ) {
        self.poll_status(metadata, resolved_name, false);
    }

    /// Update status for a caller that observes this session exactly once.
    pub fn update_status_once(
        &mut self,
        metadata: Option<&tmux::PaneMetadata>,
        resolved_name: Option<&str>,
    ) {
        self.poll_status(metadata, resolved_name, true);
    }

    /// The body both entry points share. `single_poll` says no further
    /// observation is coming, which is what decides a held proposal.
    fn poll_status(
        &mut self,
        metadata: Option<&tmux::PaneMetadata>,
        resolved_name: Option<&str>,
        single_poll: bool,
    ) {
        if single_poll {
            // This observation decides, so only this observation may propose.
            self.detection.pending = None;
        }
        let baseline = self.live_status_baseline;
        self.update_status_with_metadata_inner(metadata, resolved_name);
        if single_poll {
            if let Some(pending) = self.detection.pending.take() {
                // Only a plain Idle is ever held, so there is no error explanation to keep or
                // derive.
                self.status = pending;
                self.last_error.clear();
                self.last_error_evidence = None;
            }
        }
        if let Some(prev) = baseline {
            if prev != self.status {
                self.log_status_transition(prev);
                // last_accessed_at is deliberately NOT restamped here.
                self.set_idle_entry((self.status == Status::Idle).then(Timestamp::now));
            }
            self.note_terminal_first_turn_status(prev);
        }
        self.live_status_baseline = Some(self.status);
    }

    /// Records the tmux detection evidence behind a transition; the committed transition itself is
    /// logged at publish time in `server::push`.
    fn log_status_transition(&self, prev: Status) {
        let detection_tool =
            tmux::status_rules::detection_tool(&self.source_profile, &self.tool, &self.detect_as);
        let hook = crate::hooks::read_hook_status(&self.id);
        let hook_age_ms = crate::hooks::read_hook_status_age(&self.id).map(|age| age.as_millis());
        tracing::debug!(target: "session.status_change",
            "{} [{}] {:?} -> {:?} (hook={:?} hook_age_ms={:?} rule={})",
            self.id, detection_tool, prev, self.status, hook, hook_age_ms,
            self.detection.rule.unwrap_or("none")
        );
    }

    /// Drop a gone-pane error ([`reports_tmux_session_gone`]) left on a row that no longer has a
    /// tmux pane to speak for it, so the UI stops showing a message that cannot apply to it any more
    /// (a session converted to, or restarted in, the structured view).
    pub(crate) fn clear_stale_tmux_error(&mut self) {
        if reports_tmux_session_gone(&self.last_error) {
            self.last_error.clear();
            self.last_error_evidence = None;
        }
    }

    /// Latch an Error on a tmux failure, keeping any explanation already recorded.
    fn latch_tmux_error(&mut self, message: &str) {
        self.status = Status::Error;
        if self.last_error.is_none() {
            self.last_error.set(message.to_string());
        }
        self.last_error_check = Some(std::time::Instant::now());
        self.record_terminal_error(
            ErrorEvidenceSource::TmuxObservation,
            RuntimeEvidence::Unknown,
        );
    }

    /// Explain a pane failure from what the pane last printed, keeping any explanation already
    /// recorded. A pane that `ended` also names the remedy its restart needs, after what it printed.
    fn explain_error_from_pane(
        &mut self,
        session: &tmux::Session,
        metadata: Option<&tmux::PaneMetadata>,
        ended: bool,
    ) {
        let pane_content = self
            .last_error
            .is_none()
            .then(|| capture_for_status(session, metadata, 20));
        if ended {
            self.name_refused_restart(None, pane_content.as_deref().and_then(pane_error_line));
        }
        if let Some(pane_content) = pane_content.filter(|_| self.last_error.is_none()) {
            self.last_error
                .set(summarize_error_from_pane(&pane_content));
        }
    }

    pub(super) fn record_terminal_error(
        &mut self,
        source: ErrorEvidenceSource,
        runtime: RuntimeEvidence,
    ) {
        let mut evidence = OperationErrorEvidence::new(source, ErrorOperation::TerminalObservation);
        evidence.runtime = runtime;
        evidence.generation = Some(ErrorEvidenceGeneration::TerminalLifecycle(
            self.lifecycle_generation,
        ));
        if source == ErrorEvidenceSource::TmuxObservation {
            if runtime == RuntimeEvidence::Unknown {
                evidence.origin = Some(ErrorOrigin::TmuxObservation);
            }
            evidence.blocking_scope = Some(ErrorBlockingScope::Runtime);
        }
        self.last_error_evidence = Some(evidence);
    }

    fn observed_pane_runtime(
        metadata: Option<&tmux::PaneMetadata>,
        is_dead: bool,
    ) -> RuntimeEvidence {
        if is_dead {
            RuntimeEvidence::PaneExited { exit_code: None }
        } else if metadata.and_then(|metadata| metadata.pane_pid).is_some() {
            RuntimeEvidence::PaneAlive
        } else {
            RuntimeEvidence::Unknown
        }
    }

    /// Latch an Error for a pane tmux can't show: `message`, or when every launch of this row is
    /// refused, `lead` and the remedy. An explanation already recorded stays, and a confirmed
    /// absence marks it gone, so the Session still reads as terminated.
    fn latch_missing_pane(&mut self, absence: TmuxAbsence, message: &str, lead: &str) {
        if absence == TmuxAbsence::Gone {
            self.gone_after_unreachable();
        }
        self.name_refused_restart(Some((absence, lead)), None);
        if self.last_error.is_none() {
            self.last_error.latch_tmux(absence, message);
        } else if absence == TmuxAbsence::Gone {
            self.last_error.confirm_gone();
        }
        self.latch_tmux_error(message);
    }

    /// For a pane that ended while every launch of this row is refused: what ended it, then the
    /// fix a restart needs first. What ended it is `lead` (the pane itself is gone) followed by the
    /// diagnostic, else the diagnostic alone. The diagnostic is the one already recorded, such as
    /// a live error the agent showed, else `seen`. The remedy itself isn't stored, so after a
    /// reload or a daemon restart this is how it comes back. Once the row can launch again, a
    /// remedy already named is dropped and what ended the pane stays.
    fn name_refused_restart(&mut self, lead: Option<(TmuxAbsence, &str)>, seen: Option<String>) {
        if self.drop_remedy_if_launchable() {
            return;
        }
        let remedy = Self::command_selector_remedy(&self.id);
        let named = format!(" {REFUSED_RESTART} {remedy}");
        // A pane confirmed gone stays gone when tmux later can't be reached.
        let lead = match lead {
            Some(_) if self.last_error.absence() == Some(TmuxAbsence::Gone) => {
                Some((TmuxAbsence::Gone, TMUX_SESSION_GONE_LEAD))
            }
            lead => lead,
        };
        if self.without_named_remedy().is_some() {
            return;
        }
        let diagnostic = self.last_error.diagnostic().map(str::to_owned).or(seen);
        let ended = match (lead.map(|(_, lead)| lead), diagnostic.as_deref()) {
            (Some(lead), Some(diagnostic)) => {
                format!("{lead} {}", ended_sentence(Some(diagnostic)))
            }
            (Some(lead), None) => lead.to_string(),
            (None, diagnostic) => ended_sentence(diagnostic),
        };
        let message = format!("{ended}{named}");
        match lead {
            Some((absence, _)) => self.last_error.latch_tmux(absence, message),
            None => self.last_error.set(message),
        }
    }

    /// An unreachable latch's text, now that tmux confirms the pane gone: the plain message, or
    /// the lead before a diagnostic and remedy. Only that latch vouches the text is AoE's own, so
    /// any other error is left as written.
    fn gone_after_unreachable(&mut self) {
        if self.last_error.absence() != Some(TmuxAbsence::Unreachable) {
            return;
        }
        let Some(error) = self.last_error.as_deref() else {
            return;
        };
        let gone = if error == TMUX_SERVER_UNREACHABLE_ERROR {
            TMUX_SESSION_GONE_ERROR.to_owned()
        } else if let Some(rest) = error.strip_prefix(TMUX_SERVER_UNREACHABLE_LEAD) {
            format!("{TMUX_SESSION_GONE_LEAD}{rest}")
        } else {
            return;
        };
        self.last_error.latch_tmux(TmuxAbsence::Gone, gone);
    }

    /// The remedy reconcile a tmux latch's own poll makes ([`Self::latch_missing_pane`]).
    fn reconcile_latched_remedy(&mut self) {
        let lead = match self.last_error.absence() {
            Some(absence @ TmuxAbsence::Gone) => (absence, TMUX_SESSION_GONE_LEAD),
            Some(absence @ TmuxAbsence::Unreachable) => (absence, TMUX_SERVER_UNREACHABLE_LEAD),
            None => {
                self.drop_remedy_if_launchable();
                return;
            }
        };
        self.name_refused_restart(Some(lead), None);
    }

    /// Whether the row can launch again, having dropped a remedy already named if so. The latch
    /// stays.
    fn drop_remedy_if_launchable(&mut self) -> bool {
        if self.command_selector_refuses_launch() {
            return false;
        }
        if let Some(ended) = self.without_named_remedy() {
            self.last_error.rewrite(ended);
        }
        true
    }

    /// The `last_error` of a Terminal handoff that ended because its launch is refused.
    pub(crate) fn handoff_refused(session_id: &str) -> String {
        format!(
            "{HANDOFF_ENDED}: {}",
            Self::command_selector_remedy(session_id)
        )
    }

    /// The `last_error` of a Terminal handoff that recovery dropped because it can no longer
    /// finish, with the reason.
    pub(crate) fn handoff_dropped(reason: &str) -> String {
        format!("{HANDOFF_ENDED}: {reason}")
    }

    /// What ended the row, when its error names the remedy in either form AoE writes: a poll's
    /// [`Self::name_refused_restart`] or an ended handoff's [`Self::handoff_refused`]. A bare tmux
    /// lead reads as that latch's own message.
    fn without_named_remedy(&self) -> Option<String> {
        let error = self.last_error.as_deref()?;
        if error == Self::handoff_refused(&self.id) {
            return Some(format!("{HANDOFF_ENDED}."));
        }
        let remedy = Self::command_selector_remedy(&self.id);
        let ended = error.strip_suffix(&format!(" {REFUSED_RESTART} {remedy}"))?;
        Some(
            match ended {
                TMUX_SESSION_GONE_LEAD => TMUX_SESSION_GONE_ERROR,
                TMUX_SERVER_UNREACHABLE_LEAD => TMUX_SERVER_UNREACHABLE_ERROR,
                ended => ended,
            }
            .to_owned(),
        )
    }

    /// Sets `agent_mode` from what a poll or tick saw, by [`settle_agent_mode`].
    pub(crate) fn settle_mode(&mut self, prior: Option<String>, evidence: ModeEvidence) {
        let unread = matches!(
            self.status,
            Status::Stopped | Status::Deleting | Status::Creating
        ) || self.is_archived()
            || self.is_structured()
            || self.is_trashed();
        let held = prior.is_some() || self.agent_mode.is_some();
        let read_none = matches!(evidence, ModeEvidence::Read { label: None, .. });
        self.agent_mode = settle_agent_mode(unread, prior, evidence);
        if held && self.agent_mode.is_none() && !read_none {
            // A mode dropped without a read that showed none: the next poll must capture again,
            // or it would skip and leave the mode absent on an unchanged screen.
            self.detection.activity = None;
        }
    }

    pub(super) fn update_status_with_metadata_inner(
        &mut self,
        metadata: Option<&tmux::PaneMetadata>,
        resolved_name: Option<&str>,
    ) {
        let prior = self.agent_mode.take();
        let had_mode = prior.is_some();
        let evidence = self.poll_screen(metadata, resolved_name, had_mode);
        self.settle_mode(prior, evidence);
    }

    /// One poll, returning what it saw of the screen the mode is read from.
    fn poll_screen(
        &mut self,
        metadata: Option<&tmux::PaneMetadata>,
        resolved_name: Option<&str>,
        has_mode: bool,
    ) -> ModeEvidence {
        if matches!(
            self.status,
            Status::Stopped | Status::Deleting | Status::Creating
        ) {
            return ModeEvidence::Unread;
        }

        // Archived sessions have their tmux torn down on purpose, so probing tmux here only ever
        // produces a spurious "tmux session is gone" Error transition.
        if self.is_archived() {
            self.settle_archived_status();
            return ModeEvidence::Unread;
        }

        // Acp-mode sessions are not backed by a tmux pane; the structured view worker supervisor
        // owns their lifecycle and emits typed health events over the broadcast.
        if self.is_structured() {
            self.clear_stale_tmux_error();
            if self.status == Status::Error {
                self.status = Status::Idle;
            }
            return ModeEvidence::Unread;
        }

        // A peer process is launching this row and has not created its pane yet; the owner's
        // commit or failure write decides the outcome.
        if self.has_fresh_launch_reservation(Timestamp::now()) {
            self.status = Status::Starting;
            return ModeEvidence::Unread;
        }

        if self.status == Status::Error && self.last_error.is_some() {
            if let Some(last_check) = self.last_error_check {
                if last_check.elapsed().as_secs() < 30 {
                    // Throttles tmux probes only; the remedy follows the row's own command.
                    self.reconcile_latched_remedy();
                    return ModeEvidence::Unread;
                }
            }
        }

        if let Some(start_time) = self.last_start_time {
            if start_time.elapsed().as_secs() < Self::STARTUP_GRACE_SECS {
                self.status = Status::Starting;
                return ModeEvidence::Unread;
            }
        }

        let session = match resolved_name {
            Some(name) => tmux::Session::from_name(name),
            None => match self.tmux_session() {
                Ok(s) => s,
                Err(_) => {
                    tracing::trace!(target: "session.store",
                        "status '{}': tmux_session() failed, setting Error",
                        self.title
                    );
                    self.latch_tmux_error(
                        "Could not reach tmux. Is tmux still running on the host?",
                    );
                    return ModeEvidence::Unread;
                }
            },
        };

        match session.existence() {
            tmux::SessionExistence::Absent => {
                tracing::trace!(target: "session.store",
                    "status '{}': session.existence()=Absent (tmux name={}), setting Error",
                    self.title,
                    session.name()
                );
                self.unknown_since = None;
                self.latch_missing_pane(
                    TmuxAbsence::Gone,
                    TMUX_SESSION_GONE_ERROR,
                    TMUX_SESSION_GONE_LEAD,
                );
                return ModeEvidence::Unread;
            }
            tmux::SessionExistence::Unknown => {
                // The tmux server itself was unreachable (stale socket, refused connection), not a
                // confirmed-absent session.
                let window = if self.ever_confirmed_present {
                    UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT
                } else {
                    UNKNOWN_ERROR_WINDOW_NEVER_PRESENT
                };
                let unknown_since = *self
                    .unknown_since
                    .get_or_insert_with(std::time::Instant::now);
                if unknown_since.elapsed() < window {
                    tracing::debug!(target: "session.store",
                        "status '{}': tmux server unreachable for {:?} (< {:?} window, ever_confirmed_present={}), retaining status {:?}",
                        self.title,
                        unknown_since.elapsed(),
                        window,
                        self.ever_confirmed_present,
                        self.status
                    );
                    // The status and the capture stand through the window, so the mode does too.
                    return ModeEvidence::Kept { pane: None };
                }
                tracing::trace!(target: "session.store",
                    "status '{}': tmux server unreachable for {:?} (>= {:?} window, ever_confirmed_present={}), setting Error",
                    self.title,
                    unknown_since.elapsed(),
                    window,
                    self.ever_confirmed_present
                );
                self.latch_missing_pane(
                    TmuxAbsence::Unreachable,
                    TMUX_SERVER_UNREACHABLE_ERROR,
                    TMUX_SERVER_UNREACHABLE_LEAD,
                );
                return ModeEvidence::Unread;
            }
            tmux::SessionExistence::Present => {
                self.unknown_since = None;
                self.ever_confirmed_present = true;
                // tmux shows the pane again, so it explains itself, from a fresh capture.
                if self.last_error.absence().is_some() {
                    self.last_error.clear();
                    self.last_error_evidence = None;
                    self.detection.activity = None;
                    self.detection.captured_at = None;
                    self.detection.observation_key = None;
                    self.detection.hook = None;
                    self.detection.ended = false;
                }
            }
        }

        let is_dead = metadata
            .map(|m| m.pane_dead)
            .unwrap_or_else(|| session.is_pane_dead());

        let pane_cmd = metadata.and_then(|m| m.pane_current_command.as_deref());

        tracing::trace!(target: "session.store",
            "status '{}': exists=true, is_dead={}, pane_cmd={:?}, tool={}, cmd_override={}",
            self.title,
            is_dead,
            pane_cmd,
            self.tool,
            self.has_command_override()
        );
        if let Some((status, reported)) =
            crate::plugin::agent_integration::owned_status(self, is_dead)
        {
            self.status = status;
            self.detection.pending = None;
            // The cached capture predates this status, so reusing it would keep
            // the owned verdict once the provider stops reporting (an
            // unsupported version, for example) and pane rules take over again.
            self.detection.activity = None;
            self.detection.captured_at = None;
            self.detection.observation_key = None;
            self.detection.hook = None;
            self.detection.ended = false;
            self.detection.rule = Some(if reported {
                crate::plugin::agent_integration::OWNED_RULE
            } else {
                crate::plugin::agent_integration::OWNED_UNAVAILABLE_RULE
            });
            if self.status == Status::Error {
                if is_dead {
                    self.explain_error_from_pane(&session, metadata, true);
                    self.record_terminal_error(
                        ErrorEvidenceSource::TmuxObservation,
                        Self::observed_pane_runtime(metadata, true),
                    );
                } else if self.last_error.is_none() {
                    self.last_error
                        .set(summarize_error_from_pane(&capture_for_status(
                            &session, metadata, 20,
                        )));
                }
            } else {
                self.last_error.clear();
                self.last_error_evidence = None;
            }
            return ModeEvidence::Unread;
        }

        // Read before the identities below, so an install landing mid-poll forces the next capture.
        let rules_generation = tmux::status_rules::generation();
        // Two detection identities: hooks are installed for (and must be interpreted by) the
        // `agent_detect_as` alias when one is set, so hook reconciliation keeps the alias identity.
        let hook_alias = tmux::status_rules::effective_detect_as(
            &self.source_profile,
            &self.tool,
            &self.detect_as,
        );
        let hook_tool: &str = if hook_alias.is_empty() {
            &self.tool
        } else {
            &hook_alias
        };
        let pane_tool =
            tmux::status_rules::detection_tool(&self.source_profile, &self.tool, &self.detect_as);

        let hook = HookRead::load(&self.id);

        // A dead pane outranks every other signal, and only for a session that
        // reported hooks at all: a hookless agent's pane is allowed to end.
        if is_dead && hook.is_some() {
            self.status = Status::Error;
            self.explain_error_from_pane(&session, metadata, true);
            self.record_terminal_error(
                ErrorEvidenceSource::TmuxObservation,
                Self::observed_pane_runtime(metadata, true),
            );
            return ModeEvidence::Unread;
        }

        // A declared manifest carries no hook rule, so a plugin that writes a hook
        // file keeps that signal on the branch below, where the pane is the fallback.
        let hook_outranks_declared = hook.is_some() && !tmux::detect::has_manifest(hook_tool);
        if tmux::detector_applies(&self.source_profile, hook_tool) && !hook_outranks_declared {
            // Owned: both identities borrow `self`, which the manifest path
            // mutates.
            let agent = hook_tool.to_string();
            let rules_tool = pane_tool.to_string();
            return self.update_status_from_manifest(
                &session,
                metadata,
                (&agent, &rules_tool),
                hook,
                (is_dead, has_mode),
                rules_generation,
            );
        }

        // Agents still on hand-written detectors: the hook file decides.
        let hook = hook.map(HookRead::observation);
        let hook =
            hook.filter(|_| !tmux::status_rules::has_rules(&self.source_profile, &pane_tool));
        if let Some(hook) = hook {
            let stale_running = hook.status == Status::Running
                && hook
                    .age
                    .is_some_and(|age| age >= LEGACY_RUNNING_HOOK_MAX_AGE)
                && (tmux::has_pane_detector(&self.source_profile, &pane_tool)
                    || self.pane_is_stale_shell(metadata, &session));
            if !stale_running {
                self.status = hook.status;
                // An Error keeps its explanation, as the manifest path does.
                if hook.status == Status::Error {
                    self.explain_error_from_pane(&session, metadata, false);
                    self.record_terminal_error(
                        ErrorEvidenceSource::TerminalText,
                        Self::observed_pane_runtime(metadata, is_dead),
                    );
                } else {
                    self.last_error.clear();
                    self.last_error_evidence = None;
                }
                return ModeEvidence::Unread;
            }
            tracing::debug!(target: "session.store",
                "status '{}': {} `running` hook write is {:?} old, falling back to the pane",
                self.title, hook_tool, hook.age);
        }

        let pane_content = capture_for_status(&session, metadata, 50);
        let detected = if pane_tool == "prime-agent" {
            if is_dead {
                Status::Error
            } else {
                tmux::status_rules::detect(
                    &self.source_profile,
                    &pane_tool,
                    &crate::tmux::utils::strip_ansi(&pane_content),
                )
                .or_else(|| {
                    metadata
                        .and_then(|metadata| metadata.pane_pid)
                        .or_else(|| session.get_pane_pid())
                        .and_then(|pid| self.prime_live_status(pid))
                })
                .unwrap_or_else(|| {
                    if self.pane_is_stale_shell(metadata, &session) {
                        Status::Idle
                    } else {
                        Status::Unknown
                    }
                })
            }
        } else {
            tmux::detect_status_from_content_in(&self.source_profile, &pane_content, &pane_tool)
        };
        tracing::trace!(target: "session.store",
            "status '{}': detected={:?}, cmd_override={}, custom_cmd={}",
            self.title,
            detected,
            self.has_command_override(),
            self.has_custom_command(),
        );
        let has_command_override = self.has_command_override();
        let shell_stale = detected == Status::Idle
            && !has_command_override
            && !is_dead
            && self.pane_is_stale_shell(metadata, &session);
        self.status = resolve_detected_status(
            detected,
            is_dead,
            shell_stale,
            has_command_override,
            &pane_content,
            &self.tool,
        );

        tracing::trace!(target: "session.store", "status '{}': final={:?}", self.title, self.status);

        if self.status == Status::Error {
            if is_dead || shell_stale {
                self.name_refused_restart(None, pane_error_line(&pane_content));
            }
            if self.last_error.is_none() {
                self.last_error
                    .set(summarize_error_from_pane(&pane_content));
            }
            self.record_terminal_error(
                ErrorEvidenceSource::TerminalText,
                Self::observed_pane_runtime(metadata, is_dead),
            );
        } else {
            self.last_error.clear();
            self.last_error_evidence = None;
        }
        ModeEvidence::Unread
    }

    /// Whether the pane is sitting on a bare shell rather than the agent it was launched with: the
    /// agent exited and left the pane's shell behind.
    fn pane_is_stale_shell(
        &self,
        metadata: Option<&tmux::PaneMetadata>,
        session: &tmux::Session,
    ) -> bool {
        if self.expects_shell() {
            return false;
        }
        metadata
            .and_then(|m| {
                m.pane_current_command.as_deref().map(|current_command| {
                    tmux::utils::is_pane_running_shell_command(
                        current_command,
                        m.pane_start_command_is_protected,
                    )
                })
            })
            .unwrap_or_else(|| session.is_pane_running_shell())
    }

    /// What the agent's input box in `pane` holds, read through its detection manifest. A pane
    /// that cannot be captured within `deadline`, or an agent with no `[input_line]` table, is
    /// `Unknown`.
    pub(crate) fn input_line_in(
        &self,
        session: &tmux::Session,
        pane: &str,
        deadline: &tmux::TmuxCommandDeadline,
    ) -> tmux::InputLine {
        if !self.has_input_line() {
            return tmux::InputLine::Unknown;
        }
        let Ok(capture) = session.try_capture_pane_in_with(pane, 0, deadline) else {
            return tmux::InputLine::Unknown;
        };
        #[cfg(test)]
        tmux::test_helpers::after_input_captured(pane);
        tmux::detect::input_line(&self.input_line_tool(), &capture)
    }

    /// Whether the agent's detection manifest declares an `[input_line]` table.
    pub(crate) fn has_input_line(&self) -> bool {
        tmux::detect::has_input_line(&self.input_line_tool())
    }

    /// What the input box in `capture`, a coloured capture of the agent's pane, holds.
    pub(crate) fn input_line_of(&self, capture: &str) -> tmux::InputLine {
        tmux::detect::input_line(&self.input_line_tool(), capture)
    }

    fn input_line_tool(&self) -> std::borrow::Cow<'_, str> {
        let alias = tmux::status_rules::effective_detect_as(
            &self.source_profile,
            &self.tool,
            &self.detect_as,
        );
        if alias.is_empty() {
            std::borrow::Cow::Borrowed(&self.tool)
        } else {
            alias
        }
    }

    /// Polls [`Self::input_line_in`] until the box reads empty; once a draft is seen, only an
    /// empty read that completes before `budget` runs out passes. `blocked` decides on the plain
    /// screen each read came from, and a match ends the wait as [`tmux::InputLineWait::Blocked`]
    /// before the box's own state. `None` is a caller with nothing to match, and then no screen
    /// is read for it.
    pub(crate) fn wait_for_input_line_unless(
        &self,
        session: &tmux::Session,
        pane: &str,
        budget: std::time::Duration,
        mut blocked: Option<impl FnMut(&str) -> bool>,
    ) -> tmux::InputLineWait {
        let deadline = std::time::Instant::now() + budget;
        #[cfg(test)]
        tmux::test_helpers::record_input_wait_deadline(pane, deadline);
        let mut drafted = false;
        // The first read always gets a full command timeout, so a zero budget still reads once.
        let mut read = tmux::TmuxCommandDeadline::new();
        loop {
            let tool = self.input_line_tool();
            let has_rule = tmux::detect::has_input_line(&tool);
            // An agent with no input-line rule needs no capture of its own, but a caller's
            // blockers do, so only such a caller pays for one.
            let capture = (has_rule || blocked.is_some())
                .then(|| session.try_capture_pane_in_with(pane, 0, &read));
            let (line, screen) = match capture {
                Some(Ok(capture)) => {
                    #[cfg(test)]
                    tmux::test_helpers::after_input_captured(pane);
                    let line = if has_rule {
                        tmux::detect::input_line(&tool, &capture)
                    } else {
                        tmux::InputLine::Unknown
                    };
                    (line, Some(capture))
                }
                // An unreadable pane proves nothing about a dialog, so a caller looking for one
                // is told nobody saw the screen instead of being told it was clear.
                Some(Err(_)) if blocked.is_some() => return tmux::InputLineWait::Unreadable,
                Some(Err(_)) => (tmux::InputLine::Unknown, None),
                None => (tmux::InputLine::Unknown, None),
            };
            if let Some(blocked) = blocked.as_mut() {
                if let Some(screen) = screen {
                    if blocked(&tmux::utils::strip_ansi(&screen)) {
                        return tmux::InputLineWait::Blocked;
                    }
                }
            }
            match line {
                tmux::InputLine::Empty => {
                    return if !drafted || std::time::Instant::now() < deadline {
                        tmux::InputLineWait::Cleared
                    } else {
                        tmux::InputLineWait::Busy
                    };
                }
                tmux::InputLine::Unknown if !drafted => return tmux::InputLineWait::Cleared,
                tmux::InputLine::Unknown => {}
                tmux::InputLine::Draft => {
                    #[cfg(test)]
                    if !drafted {
                        tmux::test_helpers::observe_draft(pane);
                    }
                    drafted = true;
                }
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return tmux::InputLineWait::Busy;
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(200)));
            if std::time::Instant::now() >= deadline {
                return tmux::InputLineWait::Busy;
            }
            read = tmux::TmuxCommandDeadline::until(deadline);
        }
    }

    /// A status read of this session's pane taken now, through its detection manifest, for
    /// callers outside the poller (`aoe session show`, MCP). `None` when the agent has no
    /// manifest. `reuse` is a capture the caller already took and how many lines it holds; it is
    /// used when it covers the manifest's scope. A fresh capture reads `pane` when given, else the
    /// session's live pane. Returns the detected status (`None` for an
    /// agent-owned viewer, or for a failed capture with nothing to reuse) and the rule that
    /// decided it.
    pub(crate) fn detect_pane_now(
        &self,
        profile: &str,
        session: &tmux::Session,
        reuse: Option<(&str, usize)>,
        pane: Option<&str>,
    ) -> Option<(Option<Status>, &'static str)> {
        let dead = match pane {
            Some(pane) => tmux::utils::is_pane_dead_at(pane),
            None => session.is_pane_dead(),
        };
        if let Some((status, reported)) = crate::plugin::agent_integration::owned_status(self, dead)
        {
            let rule = if reported {
                crate::plugin::agent_integration::OWNED_RULE
            } else {
                crate::plugin::agent_integration::OWNED_UNAVAILABLE_RULE
            };
            return Some((Some(status), rule));
        }
        let alias = tmux::status_rules::effective_detect_as(profile, &self.tool, &self.detect_as);
        let manifest_tool: &str = if alias.is_empty() { &self.tool } else { &alias };
        let rules_tool = tmux::status_rules::detection_tool(profile, &self.tool, &self.detect_as);
        let plan = tmux::DetectionPlan::for_manifest(profile, &rules_tool, manifest_tool)?;
        let policy = plan.capture_policy();
        let fresh = match reuse {
            Some((_, lines)) if policy.scope.can_reuse(lines) => None,
            _ => match pane {
                Some(pane) => session.try_capture_pane_in(pane, policy.scope.lines()),
                None => session.try_capture_pane(policy.scope.lines()),
            }
            .ok(),
        };
        let Some(content) = detection_content(fresh.as_deref(), reuse) else {
            return Some((None, CAPTURE_FAILED_RULE));
        };
        let hook =
            crate::hooks::read_hook_status(&self.id).map(|status| tmux::detect::HookObservation {
                status,
                age: crate::hooks::read_hook_status_age(&self.id),
            });
        let title = match pane {
            Some(pane) => tmux::utils::pane_title_at(pane),
            None => tmux::utils::pane_title(session.name()),
        }
        .unwrap_or_default();
        let owned = !policy.observe_ownership || self.live_pane_owned(session, None, pane, dead);
        let observation = tmux::Observation::new(&title, hook, owned);
        let clean = tmux::utils::strip_ansi(content);
        let detection = plan.detect(&clean, &observation);
        Some((detection.status, detection.rule))
    }

    /// Whether the agent's own screen reads as idle by its manifest's rules, with no pane title
    /// or hook file (a predecessor launch can leave either behind) and not by the idle default.
    /// `None` when no manifest rule can read idle from the screen, or configured rules replace
    /// the manifest (their no-match default reads idle on any screen).
    pub(super) fn screen_reads_idle(&self, session: &tmux::Session, pane_id: &str) -> Option<bool> {
        let profile = &self.source_profile;
        let alias = tmux::status_rules::effective_detect_as(profile, &self.tool, &self.detect_as);
        let manifest_tool: &str = if alias.is_empty() { &self.tool } else { &alias };
        let rules_tool = tmux::status_rules::detection_tool(profile, &self.tool, &self.detect_as);
        let plan = tmux::DetectionPlan::for_manifest(profile, &rules_tool, manifest_tool)?;
        if !plan.screen_can_read_idle() {
            return None;
        }
        let Some(content) = session.capture_pane_at(pane_id, plan.capture_policy().scope.lines())
        else {
            return Some(false);
        };
        let clean = tmux::utils::strip_ansi(&content);
        let detection = plan.detect(&clean, &tmux::Observation::new("", None, true));
        Some(
            detection.status == Some(Status::Idle)
                && detection.rule != tmux::detect::Detection::idle_by_default().rule,
        )
    }

    /// [`Self::detect_pane_now`] of `pane` and what its input box holds, both from one capture,
    /// so a frame change can't pair one screen's status with another's box, plus that capture's
    /// text so a caller can match it for anything else. A failed capture is retried once, and all
    /// three are read from the one that succeeds. The box is read from the capture's visible
    /// rows, as [`Self::input_line_in`] reads it: one left in the scrollback is no box.
    pub(crate) fn detect_pane_and_input_line_now(
        &self,
        profile: &str,
        session: &tmux::Session,
        pane: &str,
    ) -> (
        Option<(Option<Status>, &'static str)>,
        tmux::InputLine,
        Option<String>,
    ) {
        let alias = tmux::status_rules::effective_detect_as(profile, &self.tool, &self.detect_as);
        let manifest_tool: &str = if alias.is_empty() { &self.tool } else { &alias };
        let rules_tool = tmux::status_rules::detection_tool(profile, &self.tool, &self.detect_as);
        let plan = tmux::DetectionPlan::for_manifest(profile, &rules_tool, manifest_tool);
        let lines = plan
            .as_ref()
            .map_or(0, |plan| plan.capture_policy().scope.lines());
        let Some(capture) = (0..2).find_map(|_| readiness_capture(session, pane, lines)) else {
            // Without a manifest, or with an integration owning it, the status never reads the
            // screen, so it is decided as usual; any other status is unreadable.
            let needs_no_screen = plan.is_none()
                || crate::plugin::agent_integration::owned_status(
                    self,
                    tmux::utils::is_pane_dead_at(pane),
                )
                .is_some();
            let status = if needs_no_screen {
                self.detect_pane_now(profile, session, None, Some(pane))
            } else {
                Some((None, CAPTURE_FAILED_RULE))
            };
            return (status, tmux::InputLine::Unknown, None);
        };
        #[cfg(test)]
        tmux::test_helpers::after_screen_captured(pane);
        let visible = if lines == 0 {
            Some(capture.as_str())
        } else {
            tmux::utils::pane_height_at(pane).map(|height| visible_rows(&capture, height))
        };
        let input = if !tmux::detect::has_input_line(&self.input_line_tool()) {
            tmux::InputLine::Unknown
        } else {
            visible.map_or(tmux::InputLine::Unknown, |rows| self.input_line_of(rows))
        };
        let status = self.detect_pane_now(profile, session, Some((&capture, lines)), Some(pane));
        // Only the visible screen, as a marker check reads it: text in the scrollback is no box
        // and no dialog.
        let screen = visible.map(tmux::utils::strip_ansi);
        (status, input, screen)
    }

    /// Whether the agent, not a shell it left, owns the session's live pane, or `pane` when
    /// given. `metadata`, when present, is the poller's read of that pane.
    pub(crate) fn live_pane_owned(
        &self,
        session: &tmux::Session,
        metadata: Option<&tmux::PaneMetadata>,
        pane: Option<&str>,
        is_dead: bool,
    ) -> bool {
        if is_dead {
            return false;
        }
        if self.expects_shell() || self.has_command_override() {
            return true;
        }
        let fetched_command;
        let command = match metadata.and_then(|m| m.pane_current_command.as_deref()) {
            Some(command) => command,
            None => {
                fetched_command = match pane {
                    Some(pane) => tmux::utils::pane_current_command_at(pane),
                    None => tmux::utils::pane_current_command(session.name()),
                };
                let Some(command) = fetched_command.as_deref() else {
                    return true;
                };
                command
            }
        };
        !tmux::utils::is_shell_command(command)
            || metadata
                .map(|m| m.pane_start_command_is_protected)
                .unwrap_or_else(|| match pane {
                    Some(pane) => tmux::utils::pane_start_command_is_protected_at(pane),
                    None => tmux::utils::pane_start_command_is_protected(session.name()),
                })
    }

    /// Resolve status from the agent's detection manifest.
    fn update_status_from_manifest(
        &mut self,
        session: &tmux::Session,
        metadata: Option<&tmux::PaneMetadata>,
        (agent, rules_tool): (&str, &str),
        hook: Option<HookRead>,
        (is_dead, has_mode): (bool, bool),
        rules_generation: u64,
    ) -> ModeEvidence {
        // An edited command can make a named remedy stale, or due again, without moving the
        // screen, so this runs before the returns below that reuse or keep the last verdict.
        if self.status == Status::Error {
            if is_dead || self.detection.ended {
                self.name_refused_restart(None, None);
            } else {
                self.drop_remedy_if_launchable();
            }
        }
        let activity = metadata.and_then(|m| m.window_activity);
        let Some(plan) = tmux::DetectionPlan::for_manifest(&self.source_profile, rules_tool, agent)
        else {
            // A plugin reload withdrew the declaration between selection and this read, so
            // nothing describes the screen now: keep the last verdict and let the next poll
            // select again.
            return ModeEvidence::Kept { pane: None };
        };
        let policy = plan.capture_policy();
        let fetched_title;
        let osc_title = match metadata.and_then(|m| m.pane_title.as_deref()) {
            Some(title) => title,
            None if policy.fetch_missing_title => {
                fetched_title = tmux::utils::pane_title(session.name()).unwrap_or_default();
                &fetched_title
            }
            None => "",
        };
        let live_owned =
            !policy.observe_ownership || self.live_pane_owned(session, metadata, None, is_dead);
        let ownership = policy.observe_ownership.then_some(live_owned);
        let observation =
            tmux::Observation::new(osc_title, hook.map(HookRead::observation), live_owned);
        let observation_key = plan.observation_key(&observation);
        // Configured rules never reuse a hook stamp, so removing them recaptures.
        let hook_stamp = hook
            .and_then(|hook| hook.stamp(plan.detector_id()))
            .filter(|_| !plan.uses_configured_rules());
        let screen_unchanged = skip_capture(
            activity,
            self.detection.activity,
            self.detection.captured_at,
            hook_reusable(
                hook,
                self.detection.hook,
                plan.detector_id(),
                plan.hook_age_bounds(),
            ) && !(hook.is_some() && plan.uses_configured_rules()),
            self.detection.pending.is_some(),
            (observation_key, rules_generation),
            (
                self.detection.observation_key,
                self.detection.rules_generation,
            ),
        );

        if screen_unchanged && self.detection.pane_dead == is_dead {
            self.detection.rule = Some("screen_unchanged");
            let pane = self.mode_pane(has_mode, metadata, session, is_dead, ownership);
            return ModeEvidence::Kept { pane: Some(pane) };
        }

        // Stamped before the capture, never after.
        let captured_at = Timestamp::now().as_unix_secs();
        let captured = try_capture_for_status(session, metadata, policy.scope.lines());
        // A failed capture must not stamp the hook, or the next poll skips the retry.
        let hook_stamp = captured.as_ref().and(hook_stamp);
        let capture_ok = captured.is_some();
        let pane_content = captured.unwrap_or_default();
        let clean = tmux::utils::strip_ansi(&pane_content);
        let detection = plan.detect(&clean, &observation);
        let label = detection.mode.map(str::to_owned);
        let mode_evidence = if capture_ok {
            let pane = self.mode_pane(label.is_some(), metadata, session, is_dead, ownership);
            ModeEvidence::Read { label, pane }
        } else {
            // A failed capture shows nothing, so the last read stands.
            let pane = self.mode_pane(has_mode, metadata, session, is_dead, ownership);
            ModeEvidence::Kept { pane: Some(pane) }
        };

        let Some(candidate) = detection.status else {
            // The screen is an agent-owned viewer; the last known status
            // stands rather than being overwritten by what a pager shows.
            self.stamp_capture(capture_ok, activity, captured_at, is_dead);
            self.detection.rule = Some(detection.rule);
            self.detection.observation_key = observation_key;
            if capture_ok {
                self.detection.rules_generation = rules_generation;
            }
            self.detection.hook = hook_stamp;
            return mode_evidence;
        };

        let has_command_override = self.has_command_override();
        // A `waiting` hook write outlives an agent that exits from an open
        // prompt, so an inferred Waiting gets the same shell check as Idle.
        let shell_stale = (candidate == Status::Idle
            || (candidate == Status::Waiting && !detection.visible))
            && !has_command_override
            && !is_dead
            && if policy.observe_ownership {
                !live_owned
            } else {
                self.pane_is_stale_shell(metadata, session)
            };
        let candidate = resolve_detected_status(
            candidate,
            is_dead,
            shell_stale,
            has_command_override,
            &pane_content,
            &self.tool,
        );

        let confirmed = self.confirm_detection(candidate, detection.visible);
        if let Some(status) = confirmed {
            self.status = status;
            self.detection.ended = status == Status::Error && (is_dead || shell_stale);
            if status == Status::Error {
                let diagnostic = detection
                    .diagnostic
                    .map(pane_status::summarize_error_diagnostic);
                if self.detection.ended {
                    self.name_refused_restart(None, diagnostic.clone());
                }
                if self.last_error.is_none() {
                    self.last_error.set(
                        diagnostic.unwrap_or_else(|| summarize_error_from_pane(&pane_content)),
                    );
                }
                self.record_terminal_error(
                    ErrorEvidenceSource::TerminalText,
                    Self::observed_pane_runtime(metadata, is_dead),
                );
            } else {
                self.last_error.clear();
                self.last_error_evidence = None;
            }
        }
        self.stamp_capture(capture_ok, activity, captured_at, is_dead);
        self.detection.rule = Some(detection.rule);
        self.detection.observation_key = observation_key;
        if capture_ok {
            self.detection.rules_generation = rules_generation;
        }
        self.detection.hook = hook_stamp;
        tracing::trace!(target: "session.store",
            "status '{}': manifest rule={} candidate={:?} visible={} -> {:?}",
            self.title, detection.rule, candidate, detection.visible, self.status);
        mode_evidence
    }

    /// A failed capture read nothing, so it leaves no stamp a later poll could skip on.
    fn stamp_capture(
        &mut self,
        capture_ok: bool,
        activity: Option<i64>,
        captured_at: i64,
        pane_dead: bool,
    ) {
        self.detection.activity = activity.filter(|_| capture_ok);
        self.detection.captured_at = capture_ok.then_some(captured_at);
        self.detection.pane_dead = pane_dead;
    }

    /// What a poll saw of the pane a mode came from. Ownership is looked up only when there is a
    /// mode to judge, so a poll without one adds no shell lookup.
    fn mode_pane(
        &self,
        judged: bool,
        metadata: Option<&tmux::PaneMetadata>,
        session: &tmux::Session,
        dead: bool,
        ownership: Option<bool>,
    ) -> ModePane {
        let agent_owns = !judged
            || self.has_command_override()
            || ownership.unwrap_or_else(|| !self.pane_is_stale_shell(metadata, session));
        ModePane { dead, agent_owns }
    }

    /// Whether `candidate` may be published now.
    fn confirm_detection(&mut self, candidate: Status, visible: bool) -> Option<Status> {
        let needs_confirmation =
            self.status == Status::Running && candidate == Status::Idle && !visible;
        if !needs_confirmation {
            self.detection.pending = None;
            return Some(candidate);
        }
        match self.detection.pending {
            Some(pending) if pending == candidate => {
                self.detection.pending = None;
                Some(candidate)
            }
            _ => {
                self.detection.pending = Some(candidate);
                None
            }
        }
    }
}

/// What a poll or tick saw of the screen the agent mode is read from.
#[derive(Debug)]
pub(crate) enum ModeEvidence {
    /// The screen wasn't looked at: grace, a reservation, the Error re-check throttle, a plugin
    /// owning the status, a stopped container.
    Unread,
    /// The last read stands: an unchanged screen, a failed capture, a tmux outage, a reload carry.
    /// `pane` is what the poll saw of the pane, if anything.
    Kept { pane: Option<ModePane> },
    /// A capture was read, and `label` is what its `[mode]` scan found.
    Read {
        label: Option<String>,
        pane: ModePane,
    },
}

/// What a poll saw of the pane a mode came from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModePane {
    dead: bool,
    /// Still the agent's: not a bare shell it exited to, or kept by a command override.
    agent_owns: bool,
}

/// The one rule for `agent_mode`, at every return of a poll or tick: a mode stands only on a row
/// whose screen polls read, only while its pane is alive and still the agent's, and only as the
/// last label a successful read found.
fn settle_agent_mode(
    unread_row: bool,
    prior: Option<String>,
    evidence: ModeEvidence,
) -> Option<String> {
    let (mode, pane) = match evidence {
        _ if unread_row => return None,
        ModeEvidence::Unread => return None,
        ModeEvidence::Kept { pane } => (prior, pane),
        ModeEvidence::Read { label, pane } => (label, Some(pane)),
    };
    match pane {
        Some(
            ModePane { dead: true, .. }
            | ModePane {
                agent_owns: false, ..
            },
        ) => None,
        _ => mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::test_helpers::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_failed_capture_falls_back_to_the_callers_or_to_nothing() {
        let cases = [
            (Some("fresh"), None, Some("fresh")),
            (Some("fresh"), Some(("reused", 40)), Some("fresh")),
            (None, Some(("reused", 40)), Some("reused")),
            (None, None, None),
        ];
        for (fresh, reuse, want) in cases {
            assert_eq!(detection_content(fresh, reuse), want, "{fresh:?} {reuse:?}");
        }
    }

    #[test]
    fn the_visible_rows_are_the_captures_last() {
        // (case, capture, height, want)
        let cases = [
            (
                "history-above",
                "old\nbox\nscreen1\nscreen2\n",
                2,
                "screen1\nscreen2\n",
            ),
            (
                "no-trailing-newline",
                "old\nscreen1\nscreen2",
                2,
                "screen1\nscreen2",
            ),
            ("shorter-than-height", "screen1\n", 5, "screen1\n"),
            (
                "whole-capture",
                "screen1\nscreen2\n",
                2,
                "screen1\nscreen2\n",
            ),
        ];
        for (case, capture, height, want) in cases {
            assert_eq!(visible_rows(capture, height), want, "{case}");
        }
    }

    #[test]
    fn skip_capture_requires_an_unchanged_pane_captured_past_its_activity_second() {
        // (activity, last activity, last capture second, hook reusable, pending) -> skip
        for (args, skip) in [
            ((Some(100), Some(100), Some(101), true, false), true),
            // A pending proposal must be resolved by a capture, not skipped past.
            ((Some(100), Some(100), Some(101), true, true), false),
            ((Some(100), Some(100), Some(101), false, false), false),
            ((Some(101), Some(100), Some(102), true, false), false),
            ((None, None, Some(101), true, false), false),
            ((Some(100), None, Some(101), true, false), false),
            // A capture inside or before the activity second proves nothing (#3624).
            ((Some(100), Some(100), Some(100), true, false), false),
            ((Some(100), Some(100), Some(99), true, false), false),
            ((Some(100), Some(100), None, true, false), false),
        ] {
            let (activity, last, taken, hook, pending) = args;
            assert_eq!(
                skip_capture(activity, last, taken, hook, pending, (None, 0), (None, 0)),
                skip,
                "{args:?}"
            );
        }
    }

    #[test]
    fn skip_capture_refuses_a_verdict_from_an_earlier_rules_generation() {
        for (generation, last, skip) in [(3, 3, true), (4, 3, false)] {
            assert_eq!(
                skip_capture(
                    Some(100),
                    Some(100),
                    Some(101),
                    true,
                    false,
                    (None, generation),
                    (None, last)
                ),
                skip,
                "{last} -> {generation}"
            );
        }
    }

    #[test]
    fn hook_reusable_only_when_the_same_write_has_crossed_no_age_bound() {
        use std::time::{Duration, SystemTime};
        let secs = Duration::from_secs;
        let t0 = SystemTime::UNIX_EPOCH + secs(1_000_000);
        let stamp = |status, modified, read_at| HookStamp {
            status,
            modified,
            read_at,
            detector: Some(1),
        };
        let read = |status, modified, read_at| HookRead {
            status,
            modified,
            read_at,
        };
        let last = stamp(Status::Running, t0, t0 + secs(5));
        let bounds = [secs(30), secs(900)];
        for (case, hook, last, want) in [
            (
                "unchanged",
                Some(read(Status::Running, Some(t0), t0 + secs(10))),
                Some(last),
                true,
            ),
            (
                "rewritten",
                Some(read(Status::Running, Some(t0 + secs(7)), t0 + secs(10))),
                Some(last),
                false,
            ),
            (
                "same status rewritten",
                Some(read(Status::Running, Some(t0 + secs(1)), t0 + secs(10))),
                Some(last),
                false,
            ),
            (
                "clock stepped back",
                Some(read(Status::Running, Some(t0), t0 + secs(2))),
                Some(last),
                false,
            ),
            (
                "status changed",
                Some(read(Status::Idle, Some(t0), t0 + secs(10))),
                Some(last),
                false,
            ),
            (
                "first bound crossed",
                Some(read(Status::Running, Some(t0), t0 + secs(31))),
                Some(last),
                false,
            ),
            (
                "first bound hit exactly",
                Some(read(Status::Running, Some(t0), t0 + secs(30))),
                Some(last),
                false,
            ),
            (
                "bound already crossed at the last read",
                Some(read(Status::Running, Some(t0), t0 + secs(40))),
                Some(stamp(Status::Running, t0, t0 + secs(35))),
                true,
            ),
            (
                "second bound crossed",
                Some(read(Status::Running, Some(t0), t0 + secs(901))),
                Some(stamp(Status::Running, t0, t0 + secs(35))),
                false,
            ),
            (
                "no mtime",
                Some(read(Status::Running, None, t0 + secs(10))),
                Some(last),
                false,
            ),
            (
                "no previous stamp",
                Some(read(Status::Running, Some(t0), t0 + secs(10))),
                None,
                false,
            ),
            ("no hook, none before", None, None, true),
            ("hook removed", None, Some(last), false),
        ] {
            assert_eq!(hook_reusable(hook, last, Some(1), bounds), want, "{case}");
        }
        assert!(
            !hook_reusable(
                Some(read(Status::Running, Some(t0), t0 + secs(10))),
                Some(last),
                Some(2),
                bounds
            ),
            "detector changed"
        );
    }

    #[test]
    fn the_agent_mode_stands_only_where_it_was_read() {
        let prior = || Some("auto mode on".to_string());
        let pane = |dead, agent_owns| ModePane { dead, agent_owns };
        let read = |agent_owns| ModeEvidence::Read {
            label: Some("plan mode on".into()),
            pane: pane(false, agent_owns),
        };
        // (case, the row is one polls never read, evidence, want)
        let cases = [
            ("unread row", true, ModeEvidence::Kept { pane: None }, None),
            ("unread row, fresh read", true, read(true), None),
            ("screen not looked at", false, ModeEvidence::Unread, None),
            (
                "outage or reload",
                false,
                ModeEvidence::Kept { pane: None },
                prior(),
            ),
            (
                "unchanged or failed, live agent",
                false,
                ModeEvidence::Kept {
                    pane: Some(pane(false, true)),
                },
                prior(),
            ),
            (
                "dead, override or not",
                false,
                ModeEvidence::Kept {
                    pane: Some(pane(true, true)),
                },
                None,
            ),
            (
                "back at a shell",
                false,
                ModeEvidence::Kept {
                    pane: Some(pane(false, false)),
                },
                None,
            ),
            ("read", false, read(true), Some("plan mode on".into())),
            ("read on a shell", false, read(false), None),
            (
                "read, dead",
                false,
                ModeEvidence::Read {
                    label: Some("plan mode on".into()),
                    pane: pane(true, true),
                },
                None,
            ),
            (
                "read, no footer",
                false,
                ModeEvidence::Read {
                    label: None,
                    pane: pane(false, true),
                },
                None,
            ),
        ];
        for (case, unread_row, evidence, want) in cases {
            assert_eq!(
                settle_agent_mode(unread_row, prior(), evidence),
                want,
                "{case}"
            );
        }
    }

    /// A mode is only shown for a screen a poll read; every other return clears it.
    #[test]
    #[serial_test::serial]
    fn a_poll_that_reads_no_screen_clears_the_agent_mode() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.modeowner"
name = "Mode owner"
version = "1.0.0"
api_version = 31
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "modeowner"
command = "modeowner"
provider_versions = ["^18"]
"#,
        )
        .unwrap();
        let _registry =
            crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            }]);
        let cache = crate::tmux::SessionCacheGuard::capture();
        let row = |edit: fn(&mut Instance)| {
            let mut inst = Instance::new("aoe_test_mode_unread", "/tmp");
            inst.status = Status::Running;
            inst.agent_mode = Some("auto mode on".into());
            edit(&mut inst);
            inst
        };
        for (case, edit) in [
            (
                "stopped",
                (|inst| inst.status = Status::Stopped) as fn(&mut Instance),
            ),
            ("deleting", |inst| inst.status = Status::Deleting),
            ("creating", |inst| inst.status = Status::Creating),
            ("archived", |inst| inst.archived_at = Some(Timestamp::now())),
            ("structured", |inst| {
                inst.view = crate::session::View::Structured
            }),
        ] {
            let mut inst = row(edit);
            inst.update_status_with_metadata_inner(None, None);
            assert_eq!(inst.agent_mode, None, "{case}");
            // A reload carrying the mode onto such a row drops it too.
            inst.settle_mode(
                Some("auto mode on".into()),
                ModeEvidence::Kept { pane: None },
            );
            assert_eq!(inst.agent_mode, None, "{case}, carried");
        }
        let mut owned = row(|inst| inst.tool = "modeowner".into());
        let name = tmux::Session::generate_name(&owned.id, &owned.title);
        cache.force_present(&[name.as_str()]);
        // A dead pane makes the plugin path skip its report read, so no hook base is involved.
        let dead = tmux::PaneMetadata {
            pane_dead: true,
            ..agent_pane_metadata("modeowner", None)
        };
        owned.update_status_with_metadata_inner(Some(&dead), Some(&name));
        assert_eq!(
            (owned.detection.rule, owned.agent_mode.as_deref()),
            (
                Some(crate::plugin::agent_integration::OWNED_UNAVAILABLE_RULE),
                None
            ),
            "plugin-owned"
        );
        assert_eq!(
            owned
                .last_error_evidence
                .as_ref()
                .map(|evidence| evidence.runtime),
            Some(RuntimeEvidence::PaneExited { exit_code: None }),
        );
        owned.update_status_with_metadata_inner(
            Some(&agent_pane_metadata("modeowner", None)),
            Some(&name),
        );
        assert_ne!(owned.status, Status::Error);
        assert!(owned.last_error.is_none());
        assert!(owned.last_error_evidence.is_none());
        let mut live = row(|_| {});
        live.settle_mode(
            Some("plan mode on".into()),
            ModeEvidence::Kept { pane: None },
        );
        assert_eq!(
            live.agent_mode.as_deref(),
            Some("plan mode on"),
            "a live row keeps it"
        );
    }

    /// A mode follows the screen it was read from: a poll that reads nothing leaves the next poll to
    /// capture again, and an exited agent's footer is no mode, whatever status a rule gives the pane.
    #[test]
    #[serial_test::serial]
    fn the_agent_mode_follows_the_screen_it_was_read_from() {
        const PROFILE: &str = "agent-mode-follows-screen-test";
        let home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            eprintln!("skipping: tmux not available");
            return;
        }
        let pane = "earlier output\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} half typed prompt\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n";
        let pane_file = home.path().join("pane.txt");
        std::fs::write(&pane_file, pane).expect("write pane fixture");
        let session_name = tmux::Session::generate_name("aoe_test_mode_screen", "mode-screen");
        let _guard = spawn_pane(
            &session_name,
            &format!("cat {}; sleep 300", shell_quote(&pane_file)),
        );
        assert!(
            wait_for_pane(&session_name, "half typed prompt"),
            "parked prompt never painted into the tmux pane"
        );
        let cache = crate::tmux::SessionCacheGuard::capture();
        let fresh = |profile: Option<&str>| {
            let mut inst = Instance::new("aoe_test_mode_screen", "/tmp");
            inst.tool = "claude".into();
            inst.view = crate::session::View::Terminal;
            if let Some(profile) = profile {
                inst.source_profile = profile.into();
            }
            inst.status = Status::Running;
            inst
        };
        let poll = |inst: &mut Instance, metadata: &tmux::PaneMetadata| {
            cache.force_present(&[session_name.as_str()]);
            inst.update_status_with_metadata_inner(Some(metadata), Some(&session_name));
        };
        // One activity second well before every capture, so an unchanged screen can skip.
        let activity = Some(Timestamp::now().as_unix_secs() - 60);
        let claude = live_pane_metadata(&session_name, "claude", activity);
        let settle = |inst: &mut Instance| {
            for _ in 0..4 {
                poll(inst, &claude);
                if inst.detection.rule == Some("screen_unchanged") {
                    break;
                }
            }
            assert_eq!(
                (inst.detection.rule, inst.agent_mode.as_deref()),
                (Some("screen_unchanged"), Some("auto mode on")),
                "an unchanged screen keeps the mode it was read with"
            );
        };

        let mut inst = fresh(None);
        for (case, edit, undo) in [
            (
                "startup grace",
                (|inst| inst.last_start_time = Some(std::time::Instant::now()))
                    as fn(&mut Instance),
                (|inst| inst.last_start_time = None) as fn(&mut Instance),
            ),
            (
                "error throttle",
                |inst| {
                    inst.status = Status::Error;
                    inst.last_error.set("pane error");
                    inst.last_error_check = Some(std::time::Instant::now());
                },
                |inst| inst.last_error_check = None,
            ),
        ] {
            settle(&mut inst);
            edit(&mut inst);
            poll(&mut inst, &claude);
            assert_eq!(inst.agent_mode, None, "{case}: no read, no mode");
            undo(&mut inst);
            poll(&mut inst, &claude);
            assert_eq!(
                (
                    inst.detection.rule == Some("screen_unchanged"),
                    inst.agent_mode.as_deref()
                ),
                (false, Some("auto mode on")),
                "{case}: the same screen is read again"
            );
        }

        // A tick that reads no screen drops the mode and the reusable capture, so the next poll at
        // the same activity reads the mode back instead of skipping.
        settle(&mut inst);
        inst.settle_mode(None, ModeEvidence::Unread);
        assert_eq!(
            inst.detection.activity, None,
            "a dropped mode leaves no reusable capture"
        );
        poll(&mut inst, &claude);
        assert_eq!(
            (
                inst.detection.rule == Some("screen_unchanged"),
                inst.agent_mode.as_deref()
            ),
            (false, Some("auto mode on")),
            "after a tick drop: the same screen is read again"
        );

        // An unreachable tmux keeps the status and the capture, and so the mode.
        settle(&mut inst);
        let status = inst.status;
        cache.force_unreachable();
        inst.update_status_with_metadata_inner(Some(&claude), Some(&session_name));
        assert_eq!(
            (inst.status, inst.agent_mode.as_deref()),
            (status, Some("auto mode on")),
            "unreachable: the mode stands with the status"
        );
        poll(&mut inst, &claude);
        assert_eq!(
            inst.agent_mode.as_deref(),
            Some("auto mode on"),
            "reachable again: the mode is still there"
        );

        // A quiet exit clears the mode even when the screen is unchanged.
        settle(&mut inst);
        let dead_unchanged = tmux::PaneMetadata {
            pane_dead: true,
            ..claude.clone()
        };
        poll(&mut inst, &dead_unchanged);
        assert_eq!(inst.agent_mode, None, "dead without new output");

        // A skip judges the pane as a read does: a shell left behind holds no mode.
        settle(&mut inst);
        let shell_unchanged = tmux::PaneMetadata {
            pane_start_command_is_protected: false,
            ..live_pane_metadata(&session_name, "bash", activity)
        };
        poll(&mut inst, &shell_unchanged);
        assert_eq!(
            (inst.detection.rule, inst.agent_mode.as_deref()),
            (Some("screen_unchanged"), None),
            "shell without new output"
        );

        // A command override keeps the mode while its wrapper lives, not once the pane has died.
        let wrapper_shell = tmux::PaneMetadata {
            pane_start_command_is_protected: false,
            ..live_pane_metadata(&session_name, "bash", None)
        };
        let wrapper_dead = tmux::PaneMetadata {
            pane_dead: true,
            ..live_pane_metadata(&session_name, "claude", None)
        };
        for (case, metadata, mode) in [
            ("wrapper, live", wrapper_shell, Some("auto mode on")),
            ("wrapper, dead pane", wrapper_dead, None),
        ] {
            let mut wrapped = fresh(None);
            wrapped.command = "my-claude-wrapper".into();
            assert!(wrapped.has_command_override(), "{case}: an override");
            poll(&mut wrapped, &metadata);
            assert_eq!(wrapped.agent_mode.as_deref(), mode, "{case}");
        }

        // A capture that fails shows nothing, so the last read stands, and leaves nothing to skip on:
        // the screen that changed meanwhile is read at the same activity.
        settle(&mut inst);
        let gone = tmux::Session::generate_name("aoe_test_mode_gone", "mode-gone");
        let moved = live_pane_metadata(&session_name, "claude", activity.map(|a| a + 1));
        for case in ["failed capture", "failed capture, retried after"] {
            cache.force_present(&[gone.as_str()]);
            inst.update_status_with_metadata_inner(Some(&moved), Some(&gone));
            assert_eq!(inst.agent_mode.as_deref(), Some("auto mode on"), "{case}");
        }
        let plan_file = home.path().join("plan.txt");
        std::fs::write(
            &plan_file,
            pane.replace("\u{23f5}\u{23f5} auto mode on", "\u{23f8} plan mode on"),
        )
        .expect("write plan fixture");
        let plan_name = tmux::Session::generate_name("aoe_test_mode_plan", "mode-plan");
        let _plan = spawn_pane(
            &plan_name,
            &format!("cat {}; sleep 300", shell_quote(&plan_file)),
        );
        assert!(wait_for_pane(&plan_name, "plan mode on"));
        let plan_moved = live_pane_metadata(&plan_name, "claude", activity.map(|a| a + 1));
        cache.force_present(&[plan_name.as_str()]);
        inst.update_status_with_metadata_inner(Some(&plan_moved), Some(&plan_name));
        assert_eq!(
            (
                inst.detection.rule != Some("screen_unchanged"),
                inst.agent_mode.as_deref()
            ),
            (true, Some("plan mode on")),
            "after a failed capture, the same activity reads the screen"
        );

        // A viewer's screen is judged before its status return, like any read.
        let viewer = home.path().join("viewer.txt");
        std::fs::write(
            &viewer,
            "earlier output\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} \n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \u{23f5}\u{23f5} auto mode on\n  Showing detailed transcript \u{b7} ctrl+o to toggle\n",
        )
        .expect("write viewer fixture");
        let viewer_name = tmux::Session::generate_name("aoe_test_mode_viewer", "mode-viewer");
        let _viewer = spawn_pane(
            &viewer_name,
            &format!("cat {}; sleep 300", shell_quote(&viewer)),
        );
        assert!(wait_for_pane(&viewer_name, "detailed transcript"));
        let viewer_bash = tmux::PaneMetadata {
            pane_start_command_is_protected: false,
            ..live_pane_metadata(&viewer_name, "bash", None)
        };
        let viewer_dead = tmux::PaneMetadata {
            pane_dead: true,
            ..live_pane_metadata(&viewer_name, "claude", None)
        };
        for (case, metadata, mode) in [
            (
                "viewer, live agent",
                live_pane_metadata(&viewer_name, "claude", None),
                Some("auto mode on"),
            ),
            ("viewer, exited to a shell", viewer_bash, None),
            ("viewer, dead pane", viewer_dead, None),
        ] {
            let mut inst = fresh(None);
            inst.status = Status::Idle;
            cache.force_present(&[viewer_name.as_str()]);
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&viewer_name));
            assert_eq!(
                (inst.detection.rule, inst.agent_mode.as_deref()),
                (Some("transcript_viewer"), mode),
                "{case}"
            );
        }

        // A rule that says Running decides the status, not whose footer is on screen.
        let _registry = install_status_rules(
            PROFILE,
            "claude",
            vec![crate::session::config::StatusRule {
                status: crate::agents::HookStatus::Running,
                contains: Some("half typed prompt".to_string()),
                regex: None,
            }],
        );
        let mut bash = live_pane_metadata(&session_name, "bash", None);
        bash.pane_start_command_is_protected = false;
        let dead = tmux::PaneMetadata {
            pane_dead: true,
            ..live_pane_metadata(&session_name, "claude", None)
        };
        for (case, metadata, mode) in [
            (
                "live agent",
                live_pane_metadata(&session_name, "claude", None),
                Some("auto mode on"),
            ),
            ("exited to a shell", bash, None),
            ("dead pane", dead, None),
        ] {
            let mut inst = fresh(Some(PROFILE));
            poll(&mut inst, &metadata);
            assert_eq!(inst.agent_mode.as_deref(), mode, "{case}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn pane_liveness_changes_invalidate_an_unchanged_capture() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::test_helpers::require_tmux!();
        let mut inst = Instance::new("aoe_test_pane_liveness", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;
        inst.status = Status::Idle;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = spawn_pane(&name, crate::tmux::test_helpers::INPUT_BOX_SCRIPT);
        assert!(wait_for_pane(&name, "for shortcuts"));
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[&name]);
        let mut metadata = live_pane_metadata(&name, "claude", Some(100));

        // Keep the same screen and activity while changing the poller's liveness input.
        for (dead, status, skipped) in [
            (false, Status::Idle, false),
            (false, Status::Idle, true),
            (true, Status::Error, false),
            (true, Status::Error, true),
            (false, Status::Idle, false),
        ] {
            metadata.pane_dead = dead;
            inst.update_status_with_metadata(Some(&metadata), Some(&name));
            assert_eq!(
                (inst.status, inst.detection.rule == Some("screen_unchanged")),
                (status, skipped),
                "pane_dead={dead}, rule={:?}",
                inst.detection.rule
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn unchanged_hooked_session_costs_no_capture_until_the_hook_is_rewritten() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_5788_hook_skip", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _pane = spawn_pane(&name, "sleep 300");
        let metadata = live_pane_metadata(&name, "claude", Some(100));
        write_hook_status(&inst.id, "idle");

        let poll_forks = |inst: &mut Instance| {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            crate::tmux::fork_probe::take()
        };

        assert!(poll_forks(&mut inst) > 0, "the first poll captures");
        assert_eq!(
            inst.detection.activity,
            Some(100),
            "the first capture succeeds"
        );
        assert_eq!(poll_forks(&mut inst), 0, "an unchanged hook and screen");
        assert_eq!(poll_forks(&mut inst), 0, "and again");

        set_hook_status_mtime(
            &inst.id,
            std::time::SystemTime::now() - std::time::Duration::from_secs(5),
        );
        assert!(poll_forks(&mut inst) > 0, "a hook write captures");
        assert_eq!(poll_forks(&mut inst), 0, "once");

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    /// #3738: a dev server left running must not hold Running past the limit, whether the Daemon
    /// watched the limit pass over an unchanged screen or restarted in between.
    #[test]
    #[serial_test::serial]
    fn claude_background_shell_hold_ends_for_a_running_and_a_restarted_daemon() {
        let home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let secs = std::time::Duration::from_secs;
        let limit = tmux::detect::rule_max_age("claude", "background_shell")
            .expect("background_shell declares a bound");

        let mut inst = Instance::new("aoe_test_6910_shell_hold", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);

        let rule = "─".repeat(60);
        let pane_file = home.path().join("pane.txt");
        std::fs::write(
            &pane_file,
            format!("✻ Worked for 21m 25s · 1 shell still running\n\n{rule}\n❯ \n{rule}\nend\n"),
        )
        .expect("write pane fixture");
        let _pane = spawn_pane(
            &name,
            &format!("cat {}; sleep 300", shell_quote(&pane_file)),
        );
        assert!(wait_for_pane(&name, "end"), "the fixture never painted");
        let metadata = live_pane_metadata(&name, "claude", Some(100));

        write_hook_status(&inst.id, "idle");
        inst.update_status_with_metadata(Some(&metadata), None);
        assert_eq!(inst.status, Status::Running, "just after Stop");
        let stored = serde_json::to_string(&inst).expect("store the row");

        set_hook_status_mtime(&inst.id, std::time::SystemTime::now() - limit - secs(1));
        // The last poll saw this same write just before the limit.
        let modified = HookRead::load(&inst.id)
            .and_then(|hook| hook.modified)
            .expect("hook mtime");
        let stamp = inst.detection.hook.as_mut().expect("the poll stamps it");
        stamp.modified = modified;
        stamp.read_at = modified + limit - secs(1);
        inst.update_status_with_metadata(Some(&metadata), None);
        assert_eq!(inst.status, Status::Idle, "running Daemon");

        let mut restarted: Instance = serde_json::from_str(&stored).expect("load the row");
        assert_eq!(restarted.status, Status::Running, "fixture invariant");
        restarted.update_status_with_metadata(Some(&metadata), None);
        assert_eq!(restarted.status, Status::Idle, "restarted Daemon");

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    /// A plugin that writes hook files keeps that signal when it also declares
    /// pane rules: a declared manifest has no hook rule, so the pane stays the
    /// fallback instead of outranking the agent's own report.
    #[test]
    #[serial_test::serial]
    fn a_declared_pane_fallback_keeps_the_plugins_hook_status() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.hooked-panes"
name = "Hooked panes"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "hookedhelper"
command = "hookedhelper"
provider_versions = [">=1.0.0"]
[agent_integrations.hooks]
settings_rel_path = ".example/settings.json"
format = "json_settings"
[[agent_integrations.hooks.events]]
event = "Stop"
status = "idle"
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "working"
"#,
        )
        .unwrap();
        let _registry =
            crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: crate::plugin::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            }]);
        let cache = crate::tmux::SessionCacheGuard::capture();
        let mut inst = Instance::new("aoe_test_declared_hook_wins", "/tmp");
        inst.tool = "hookedhelper".into();
        inst.view = crate::session::View::Terminal;
        inst.status = Status::Running;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        cache.force_present(&[name.as_str()]);
        write_hook_status(&inst.id, "waiting");

        inst.update_status_with_metadata_inner(None, Some(&name));
        assert_eq!(inst.status, Status::Waiting, "the hook write decides");
        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    #[test]
    #[serial_test::serial]
    fn alias_only_detector_swap_recaptures_a_hooked_session() {
        const PROFILE: &str = "hooked-alias-swap-recapture-test";
        let install_alias = |target: &str| {
            let mut config = crate::session::Config::default();
            config
                .session
                .agent_detect_as
                .insert("claude".to_string(), target.to_string());
            crate::tmux::status_rules::install_from_config(PROFILE, &config);
        };
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_hook_alias_swap", "/tmp");
        inst.tool = "claude".into();
        inst.source_profile = PROFILE.to_string();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _pane = spawn_pane(
            &name,
            "printf '\\342\\234\\266 Working\\342\\200\\246\\n'; sleep 300",
        );
        assert!(wait_for_pane(&name, "Working"));
        let metadata = agent_pane_metadata("claude", Some(100));
        write_hook_status(&inst.id, "idle");

        let poll_forks = |inst: &mut Instance| {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            crate::tmux::fork_probe::take()
        };

        install_alias("claude");
        assert!(poll_forks(&mut inst) > 0, "the first poll captures");
        assert_eq!(poll_forks(&mut inst), 0, "an unchanged hook and screen");
        assert_eq!(inst.status, Status::Running);

        install_alias("codex");
        assert!(poll_forks(&mut inst) > 0, "an alias edit recaptures");
        // A move to Idle is proposed first and published by the next agreeing poll.
        assert!(poll_forks(&mut inst) > 0, "the proposal is confirmed");
        assert_eq!(inst.status, Status::Idle, "the new detector decides");
        assert_eq!(poll_forks(&mut inst), 0, "and the new verdict is reused");

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    #[test]
    #[serial_test::serial]
    fn hooked_session_with_configured_rules_recaptures_every_poll() {
        use crate::agents::HookStatus;
        const PROFILE: &str = "hooked-configured-rules-recapture-test";
        let rule = |status| {
            vec![crate::session::config::StatusRule {
                status,
                contains: Some("rules-marker".to_string()),
                regex: None,
            }]
        };
        let _registry = install_status_rules(PROFILE, "claude", rule(HookStatus::Running));
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_hook_rules_recapture", "/tmp");
        inst.tool = "claude".into();
        inst.source_profile = PROFILE.to_string();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _pane = spawn_pane(&name, "echo rules-marker; sleep 300");
        assert!(wait_for_pane(&name, "rules-marker"));
        let metadata = agent_pane_metadata("claude", Some(100));
        write_hook_status(&inst.id, "idle");

        let poll_forks = |inst: &mut Instance| {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            crate::tmux::fork_probe::take()
        };

        for poll in ["first", "unchanged", "unchanged again"] {
            assert!(poll_forks(&mut inst) > 0, "{poll} poll recaptures");
        }
        assert_eq!(inst.status, Status::Running);

        let _edited = install_status_rules(PROFILE, "claude", rule(HookStatus::Waiting));
        assert!(poll_forks(&mut inst) > 0, "a rule edit recaptures");
        assert_eq!(inst.status, Status::Waiting);

        let _removed = install_status_rules(PROFILE, "claude", Vec::new());
        assert!(poll_forks(&mut inst) > 0, "removing the rules recaptures");
        assert_eq!(inst.status, Status::Idle);

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    #[test]
    #[serial_test::serial]
    fn hookless_session_with_configured_rules_recaptures_after_a_rule_install() {
        use crate::agents::HookStatus;
        const PROFILE: &str = "hookless-configured-rules-recapture-test";
        let rule = |status| {
            vec![crate::session::config::StatusRule {
                status,
                contains: Some("rules-marker".to_string()),
                regex: None,
            }]
        };
        let _registry = install_status_rules(PROFILE, "claude", rule(HookStatus::Waiting));
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_6228_hookless_rules", "/tmp");
        inst.tool = "claude".into();
        inst.source_profile = PROFILE.to_string();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _pane = spawn_pane(&name, "echo rules-marker; sleep 300");
        assert!(wait_for_pane(&name, "rules-marker"));
        let metadata = agent_pane_metadata("claude", Some(100));

        let poll_forks = |inst: &mut Instance| {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            crate::tmux::fork_probe::take()
        };

        assert!(poll_forks(&mut inst) > 0, "first poll captures");
        assert_eq!(
            poll_forks(&mut inst),
            0,
            "an unchanged pane reuses the verdict"
        );
        assert_eq!(inst.status, Status::Waiting);

        let _edited = install_status_rules(PROFILE, "claude", rule(HookStatus::Error));
        assert!(poll_forks(&mut inst) > 0, "a rule edit recaptures");
        assert_eq!(inst.status, Status::Error);
        assert_eq!(poll_forks(&mut inst), 0, "and the new verdict is reused");
    }

    #[test]
    #[serial_test::serial]
    fn failed_capture_under_configured_rules_is_retried_on_the_next_poll() {
        use crate::agents::HookStatus;
        const PROFILE: &str = "failed-capture-rules-retry-test";
        let _registry = install_status_rules(
            PROFILE,
            "claude",
            vec![crate::session::config::StatusRule {
                status: HookStatus::Running,
                contains: Some("rules-marker".to_string()),
                regex: None,
            }],
        );
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_6228_failed_capture", "/tmp");
        inst.tool = "claude".into();
        inst.source_profile = PROFILE.to_string();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        let metadata = agent_pane_metadata("claude", Some(100));

        for poll in ["first", "unchanged"] {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            assert!(
                crate::tmux::fork_probe::take() > 0,
                "{poll} poll recaptures after a failed capture"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn failed_capture_of_hooked_session_is_retried_on_the_next_poll() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("aoe_test_5788_hook_retry", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        let metadata = agent_pane_metadata("claude", Some(100));
        write_hook_status(&inst.id, "idle");

        for poll in ["first", "unchanged"] {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            inst.update_status_with_metadata(Some(&metadata), None);
            assert!(
                crate::tmux::fork_probe::take() > 0,
                "{poll} poll recaptures after a failed capture"
            );
        }

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    #[test]
    fn observation_changes_invalidate_cached_status_in_both_directions() {
        let plan =
            tmux::DetectionPlan::for_manifest("observation-cache-test", "omp", "omp").unwrap();
        let unmarked = plan.observation_key(&tmux::Observation::new("", None, true));
        let working = plan.observation_key(&tmux::Observation::new("π ⠋ Task", None, true));
        let next_frame =
            plan.observation_key(&tmux::Observation::new("π / Other title", None, true));
        let unowned = plan.observation_key(&tmux::Observation::new("π ⠋ Task", None, false));
        for (current, previous, skip) in [
            (unmarked, unmarked, true),
            (working, working, true),
            (next_frame, working, true),
            (unowned, unowned, true),
            (working, unmarked, false),
            (unmarked, working, false),
            (unowned, working, false),
            (working, unowned, false),
            (unowned, unmarked, false),
            (unmarked, unowned, false),
            (unmarked, None, false),
            (None, working, false),
        ] {
            assert_eq!(
                skip_capture(
                    Some(100),
                    Some(100),
                    Some(101),
                    true,
                    false,
                    (current, 0),
                    (previous, 0)
                ),
                skip,
                "{previous:?} -> {current:?}",
            );
        }
    }

    #[test]
    fn archive_and_archived_poll_settle_live_status_and_keep_resting_ones() {
        type Settle = fn(&mut Instance);
        let entries: [(&str, Settle); 2] = [
            ("archive", |inst| inst.archive()),
            ("archived poll", |inst| {
                inst.archived_at = Some(Timestamp::now());
                inst.update_status_with_metadata(None, None);
            }),
        ];
        for (entry, settle) in entries {
            for (status, expected) in [
                (Status::Running, Status::Idle),
                (Status::Waiting, Status::Idle),
                (Status::Starting, Status::Idle),
                (Status::Idle, Status::Idle),
                (Status::Stopped, Status::Stopped),
                (Status::Error, Status::Error),
                (Status::Unknown, Status::Unknown),
            ] {
                let mut inst = Instance::new("test", "/tmp/test");
                inst.status = status;
                settle(&mut inst);
                assert!(inst.is_archived());
                assert_eq!(inst.status, expected, "{entry} {status:?}");
            }
        }

        // Archiving kills tmux on purpose: no Error for the missing session (#2206).
        let mut inst = Instance::new("test", "/tmp/test");
        inst.archive();
        inst.update_status_with_metadata(None, None);
        assert_eq!(
            (inst.status, inst.last_error.as_deref()),
            (Status::Idle, None)
        );

        // A genuine failure survives archive and unarchive.
        inst.status = Status::Error;
        inst.last_error.set("agent crashed".to_string());
        inst.update_status_with_metadata(None, None);
        assert_eq!(inst.status, Status::Error);
        inst.unarchive();
        inst.update_status_with_metadata(None, None);
        assert_eq!(inst.status, Status::Error);
        assert_eq!(inst.last_error.as_deref(), Some("agent crashed"));
    }

    #[test]
    fn confirm_detection_holds_only_unwitnessed_idle() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Running;
        assert_eq!(inst.confirm_detection(Status::Idle, false), None);
        assert_eq!(inst.status, Status::Running);
        assert_eq!(
            inst.confirm_detection(Status::Idle, false),
            Some(Status::Idle)
        );

        // Chrome-witnessed idle and every other direction publish immediately.
        for (from, to, witnessed) in [
            (Status::Running, Status::Idle, true),
            (Status::Idle, Status::Running, false),
            (Status::Running, Status::Waiting, false),
        ] {
            inst.status = from;
            assert_eq!(
                inst.confirm_detection(to, witnessed),
                Some(to),
                "{from:?}->{to:?}"
            );
        }

        // A proposal that changes before it is confirmed starts over.
        inst.status = Status::Running;
        assert_eq!(inst.confirm_detection(Status::Idle, false), None);
        assert_eq!(
            inst.confirm_detection(Status::Waiting, false),
            Some(Status::Waiting)
        );
        assert!(inst.detection.pending.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn tmux_existence_decides_error_latching() {
        let never = UNKNOWN_ERROR_WINDOW_NEVER_PRESENT + Duration::from_millis(1);
        let confirmed = UNKNOWN_ERROR_WINDOW_CONFIRMED_PRESENT + Duration::from_millis(1);
        // (label, reachable, start status, prior error, ever present, unknown streak,
        //  expected status, expected error)
        type StatusCase = (
            &'static str,
            bool,
            Status,
            Option<&'static str>,
            bool,
            Option<Duration>,
            Status,
            Option<&'static str>,
        );
        let cases: [StatusCase; 7] = [
            (
                "confirmed absent latches",
                true,
                Status::Running,
                None,
                false,
                None,
                Status::Error,
                Some(TMUX_SESSION_GONE_ERROR),
            ),
            (
                "unreachable retains running",
                false,
                Status::Running,
                None,
                false,
                None,
                Status::Running,
                None,
            ),
            (
                "unreachable keeps a real error",
                false,
                Status::Error,
                Some("agent crashed"),
                false,
                None,
                Status::Error,
                Some("agent crashed"),
            ),
            (
                "never present escalates past fast window",
                false,
                Status::Idle,
                None,
                false,
                Some(never),
                Status::Error,
                Some(TMUX_SERVER_UNREACHABLE_ERROR),
            ),
            (
                "never present absorbs a fresh streak",
                false,
                Status::Idle,
                None,
                false,
                Some(Duration::from_millis(500)),
                Status::Idle,
                None,
            ),
            (
                "confirmed rides out an 11s blip",
                false,
                Status::Running,
                None,
                true,
                Some(Duration::from_secs(11)),
                Status::Running,
                None,
            ),
            (
                "confirmed escalates past long window",
                false,
                Status::Running,
                None,
                true,
                Some(confirmed),
                Status::Error,
                Some(TMUX_SERVER_UNREACHABLE_ERROR),
            ),
        ];
        for (label, reachable, status, error, ever, streak, want_status, want_error) in cases {
            let mut inst = Instance::new("existence", "/tmp/existence");
            inst.status = status;
            if let Some(error) = error {
                inst.last_error.set(error);
            }
            inst.ever_confirmed_present = ever;
            inst.unknown_since = streak.map(|age| Instant::now() - age);
            let guard = crate::tmux::SessionCacheGuard::capture();
            if reachable {
                guard.force_present(&["some_other_session"]);
            } else {
                guard.force_unreachable();
            }
            inst.update_status_with_metadata_inner(None, None);
            assert_eq!(inst.status, want_status, "{label}");
            assert_eq!(inst.last_error.as_deref(), want_error, "{label}");
            assert_eq!(
                inst.last_error_check.is_some(),
                want_status == Status::Error && status != Status::Error,
                "{label}"
            );
        }

        // Present clears a streak and marks the session confirmed alive.
        let mut inst = Instance::new("present-clears-unknown", "/tmp/present-clears-unknown");
        inst.latch_missing_pane(
            TmuxAbsence::Unreachable,
            TMUX_SERVER_UNREACHABLE_ERROR,
            TMUX_SERVER_UNREACHABLE_LEAD,
        );
        inst.last_error_check = None;
        inst.unknown_since = Some(Instant::now() - Duration::from_secs(2));
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let guard = crate::tmux::SessionCacheGuard::capture();
        guard.force_present(&[name.as_str()]);
        inst.update_status_with_metadata_inner(None, None);
        assert!(inst.ever_confirmed_present);
        assert_eq!(inst.unknown_since, None);
        assert!(inst.last_error.absence().is_none());
        assert!(inst.last_error_evidence.is_none());
    }

    /// A row whose launch is still reserved by another process reads Starting, not a missing pane.
    #[test]
    #[serial_test::serial]
    fn reserved_launch_without_a_pane_reads_starting() {
        let _cache = force_session_absent();
        let now = Timestamp::now();
        for (op, at, want) in [
            (LifecycleOperation::Launch, now, Status::Starting),
            (
                LifecycleOperation::Launch,
                now - Instance::LIFECYCLE_RESERVATION_TTL,
                Status::Error,
            ),
            (LifecycleOperation::Stop, now, Status::Error),
        ] {
            let mut inst = Instance::new("reserved", "/tmp/reserved");
            inst.status = Status::Starting;
            inst.lifecycle_reservation = Some(LifecycleReservation {
                op,
                generation: inst.lifecycle_generation,
                at,
            });
            inst.update_status_with_metadata(None, None);
            assert_eq!(inst.status, want, "{op:?} at {at}");
        }
    }

    /// The poll loops resolve the live tmux name once against the batch snapshot.
    #[test]
    #[serial_test::serial]
    fn update_status_probes_the_resolved_name_not_the_title() {
        let resolved = format!("{}live_elsewhere_00000000", crate::tmux::SESSION_PREFIX);
        let guard = crate::tmux::SessionCacheGuard::capture();

        let mut inst = Instance::new("resolve-r2", "/tmp/resolve-r2");
        inst.status = Status::Running;
        guard.force_present(&[resolved.as_str()]);
        inst.update_status_with_metadata_inner(None, Some(&resolved));
        assert!(inst.ever_confirmed_present);
        assert_ne!(inst.status, Status::Error);

        let mut untold = Instance::new("resolve-r2", "/tmp/resolve-r2");
        untold.status = Status::Running;
        guard.force_present(&[resolved.as_str()]);
        untold.update_status_with_metadata_inner(None, None);
        assert_eq!(untold.status, Status::Error);
        assert_eq!(untold.last_error.as_deref(), Some(TMUX_SESSION_GONE_ERROR));
        // Nothing on disk carries the latch, so a fresh row's poll makes it.
        assert_eq!(untold.last_error.absence(), Some(TmuxAbsence::Gone));
    }

    /// A passive poll re-anchors `idle_entered_at` only on a transition from a live baseline and
    /// never writes the user-gesture `last_accessed_at` (#2690, #3465).
    #[test]
    #[serial_test::serial]
    fn status_poll_bookkeeping_never_restamps_user_touch() {
        let stale = Some(Timestamp::now() - crate::time::Duration::hours(2));
        let _cache = force_session_absent();
        // (baseline, disk status, expected idle_entered_at after the Error detection)
        for (baseline, status, idle_after) in [
            (None, Status::Starting, stale),
            (Some(Status::Idle), Status::Idle, None),
            (Some(Status::Error), Status::Error, stale),
        ] {
            let mut inst = Instance::new("test", "/tmp/test");
            assert_eq!(inst.live_status_baseline, None);
            inst.live_status_baseline = baseline;
            inst.status = status;
            inst.idle_entered_at = stale;
            inst.last_accessed_at = stale;
            for _ in 0..2 {
                inst.update_status_with_metadata(None, None);
                assert_eq!(inst.status, Status::Error);
                assert_eq!(inst.idle_entered_at, idle_after, "{baseline:?}");
                assert_eq!(inst.last_accessed_at, stale, "{baseline:?}");
                assert_eq!(inst.live_status_baseline, Some(Status::Error));
            }
        }

        let mut untouched = Instance::new("test", "/tmp/test");
        untouched.status = Status::Starting;
        untouched.update_status_with_metadata(None, None);
        assert_eq!(untouched.last_accessed_at, None);
    }

    #[test]
    fn archived_status_transitions_reanchor_idle_without_touching_last_accessed() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.archive();
        inst.live_status_baseline = Some(Status::Idle);
        inst.status = Status::Unknown;
        let user_touch = Some(Timestamp::now() - crate::time::Duration::hours(2));
        inst.last_accessed_at = user_touch;

        inst.update_status_with_metadata(None, None);
        assert_eq!(inst.status, Status::Unknown);
        assert_eq!(inst.idle_entered_at, None);
        assert_eq!(inst.last_accessed_at, user_touch);
        assert_eq!(inst.live_status_baseline, Some(Status::Unknown));

        inst.status = Status::Idle;
        inst.update_status_with_metadata(None, None);
        assert!(inst.idle_entered_at.is_some());
        assert_eq!(inst.last_accessed_at, user_touch);
        assert_eq!(inst.live_status_baseline, Some(Status::Idle));
    }

    fn tmux_available() -> bool {
        crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn shell_quote(path: &std::path::Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', r#"'\''"#))
    }

    /// Start a detached 120x40 tmux session running `launch`; killed when the guard drops.
    fn spawn_pane(name: &str, launch: &str) -> crate::tmux::test_helpers::TmuxTestSession {
        let guard = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        let mut args = [
            "new-session",
            "-d",
            "-s",
            name,
            "-x",
            "120",
            "-y",
            "40",
            launch,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        tmux::utils::append_pane_base_index_args(&mut args, name);
        let _diag =
            crate::test_diag::on_panic("spawn_pane", crate::tmux::test_helpers::server_state);
        crate::tmux::test_helpers::settle_server();
        let created = crate::tmux::tmux_command()
            .args(args)
            .output()
            .expect("spawn tmux");
        assert!(
            created.status.success(),
            "tmux new-session failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        guard
    }

    fn wait_for_pane(name: &str, needle: &str) -> bool {
        for _ in 0..100 {
            let cap = crate::tmux::tmux_command()
                .args(["capture-pane", "-p", "-t", name])
                .output();
            if cap.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(needle)) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    #[test]
    #[serial_test::serial]
    fn a_dead_hookless_pane_with_a_running_last_frame_is_error() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let home = crate::session::test_support::isolate_app_dir();
        let frame = home.path().join("running.txt");
        std::fs::write(
            &frame,
            format!("{}\u{2736} Working\u{2026} (5s)\n", "\n".repeat(150)),
        )
        .expect("write frame");
        for (dead, want) in [(true, Status::Error), (false, Status::Running)] {
            let mut inst = Instance::new("hookless", "/tmp/hookless");
            inst.tool = "claude".into();
            inst.command = "claude".into();
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&frame)));
            assert!(
                wait_for_pane(&name, "Working"),
                "running frame never painted"
            );
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = tmux::PaneMetadata {
                pane_dead: dead,
                ..agent_pane_metadata("claude", None)
            };
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
            assert_eq!(inst.status, want, "dead={dead}");
        }
    }

    /// A read of a given pane takes that pane's title and death, not the first pane's: a working
    /// title on another pane doesn't make an idle prompt read as running, and a dead first pane
    /// doesn't make a live pinned one read as not the agent's.
    #[test]
    #[serial_test::serial]
    fn a_pane_read_takes_that_panes_title() {
        let _home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // (case, tool, first pane's title, whether the first pane is dead, pinned pane's script
        // and title, want)
        let cases = [
            (
                "claude-first-pane-titled",
                "claude",
                Some("\u{2810} Working"),
                false,
                crate::tmux::test_helpers::INPUT_BOX_SCRIPT,
                None,
                Status::Idle,
            ),
            (
                "omp-dead-first-pane",
                "omp",
                None,
                true,
                "exec cat",
                Some("π \u{280b} Working"),
                Status::Running,
            ),
        ];
        for (case, tool, first_title, first_dead, script, pinned_title, want) in cases {
            let mut inst = Instance::new(&format!("aoe_test_pane_read_{tool}"), "/tmp");
            inst.tool = tool.into();
            inst.view = crate::session::View::Terminal;
            let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _guard = spawn_pane(&session_name, "exec cat");
            let first = format!("={session_name}:^");
            if let Some(title) = first_title {
                let titled = crate::tmux::tmux_command()
                    .args(["select-pane", "-t", &first, "-T", title])
                    .status()
                    .unwrap();
                assert!(titled.success(), "{case}");
            }
            let pinned = crate::tmux::test_helpers::split_pane(&session_name, script);
            if let Some(title) = pinned_title {
                let titled = crate::tmux::tmux_command()
                    .args(["select-pane", "-t", &pinned, "-T", title])
                    .status()
                    .unwrap();
                assert!(titled.success(), "{case}");
            }
            if first_dead {
                let first_id = tmux::utils::first_pane_id(&session_name).expect("first pane");
                for args in [
                    vec!["set-option", "-p", "-t", &first_id, "remain-on-exit", "on"],
                    vec!["send-keys", "-t", &first_id, "C-d"],
                ] {
                    let ran = crate::tmux::tmux_command().args(&args).status().unwrap();
                    assert!(ran.success(), "{case}: {args:?}");
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                while !tmux::utils::is_pane_dead_at(&first_id) {
                    assert!(Instant::now() < deadline, "{case}: the first pane dies");
                    std::thread::sleep(Duration::from_millis(50));
                }
            } else {
                assert!(
                    wait_for_pane(&pinned, "for shortcuts"),
                    "{case}: the box never painted"
                );
            }
            crate::tmux::refresh_session_cache();
            let session = tmux::Session::from_name(&session_name);

            let (status, rule) = inst
                .detect_pane_now(&inst.source_profile, &session, None, Some(&pinned))
                .expect("the agent has a manifest");
            assert_eq!(status, Some(want), "{case}: {rule}");
        }
    }

    /// End-to-end regression for #1913 through the real status pipeline.
    #[test]
    #[serial_test::serial]
    fn update_status_reconciles_running_hook_to_waiting_on_claude_approval_prompt() {
        let home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let mut inst = Instance::new("aoe_test_1913_wait", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;

        // The approval prompt remains visible above the live spinner.
        let pane = "  Bash command\n    \
touch /tmp/aoe_test_1913/marker.txt\n    Create marker file\n  \
Do you want to proceed?\n  \u{276f} 1. Yes\n    \
2. Yes, and always allow access to this project\n    3. No\n  \
Esc to cancel \u{b7} Tab to amend \u{b7} ctrl+e to explain\n\
\u{2736} Herding\u{2026} (53s \u{b7} \u{2193} 7.0k tokens)\n";
        let pane_file = home.path().join("pane.txt");
        std::fs::write(&pane_file, pane).expect("write pane fixture");

        let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _guard = spawn_pane(
            &session_name,
            &format!("cat {}; sleep 300", shell_quote(&pane_file)),
        );

        // A stale running hook must not hide a visible approval prompt.
        write_hook_status(&inst.id, "running");
        assert_eq!(
            crate::hooks::read_hook_status(&inst.id),
            Some(Status::Running)
        );
        assert!(
            wait_for_pane(&session_name, "Do you want to proceed?"),
            "approval prompt never painted into the tmux pane"
        );

        crate::tmux::refresh_session_cache();
        inst.update_status_with_metadata(None, None);

        crate::hooks::cleanup_hook_status_dir(&inst.id);

        assert_eq!(
            inst.status,
            Status::Waiting,
            "Claude blocked on an approval prompt must reconcile Running -> Waiting (#1913)"
        );
    }

    #[test]
    #[serial_test::serial]
    fn capture_by_known_pane_id_skips_the_pane_lookup_forks() {
        let _home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let name = tmux::Session::generate_name("aoe_test_5788_cap", "pane id capture");
        let _guard = spawn_pane(&name, "echo pane-id-marker; sleep 300");
        assert!(wait_for_pane(&name, "pane-id-marker"));
        crate::tmux::refresh_session_cache();
        let session = tmux::Session::from_name(&name);
        let mut metadata = live_pane_metadata(&name, "sleep", None);

        let forks = |metadata: Option<&tmux::PaneMetadata>, session: &tmux::Session| {
            let _ = crate::tmux::fork_probe::take();
            let _probe = crate::tmux::fork_probe::arm();
            let out = capture_for_status(session, metadata, 20);
            (out, crate::tmux::fork_probe::take())
        };

        let (out, count) = forks(Some(&metadata), &session);
        assert!(out.contains("pane-id-marker"), "{out:?}");
        assert_eq!(count, 1, "only capture-pane may fork when the id is known");

        let (out, count) = forks(None, &session);
        assert!(out.contains("pane-id-marker"), "{out:?}");
        assert!(count > 1, "the fallback still resolves the pane first");

        metadata.pane_id = "%999999".into();
        let (out, count) = forks(Some(&metadata), &session);
        assert!(
            out.contains("pane-id-marker"),
            "a stale id falls back: {out:?}"
        );
        assert!(
            count > 1,
            "the fallback resolves the pane after the failed id"
        );

        // A live pane moved into another session is not this session's pane.
        let other = tmux::Session::generate_name("aoe_test_5788_cap", "pane id moved");
        let _other_guard = spawn_pane(&other, "echo aoe-owns; sleep 300");
        assert!(wait_for_pane(&other, "aoe-owns"));
        let moved = tmux::first_pane_id(&other).expect("other pane id");
        metadata.pane_id = moved.clone();
        let (out, count) = forks(Some(&metadata), &session);
        assert!(
            out.contains("pane-id-marker"),
            "a pane of another session falls back: {out:?}"
        );
        assert!(count > 1, "the foreign pane id is rejected, then resolved");
        assert!(session.capture_pane_at(&moved, 20).is_none());

        // A window linked into a session tmux prefers still belongs to this one.
        let linked = tmux::Session::generate_name("aoe_test_5788_cap", "pane id linked");
        let _linked_guard = spawn_pane(&linked, "sleep 300");
        let own = tmux::first_pane_id(&name).expect("own pane id");
        let linked_in = crate::tmux::tmux_command()
            .args([
                "link-window",
                "-s",
                &format!("={name}:^"),
                "-t",
                &format!("={linked}:"),
            ])
            .output()
            .expect("link-window");
        assert!(linked_in.status.success(), "{linked_in:?}");
        let preferred = crate::tmux::tmux_command()
            .args(["display-message", "-p", "-t", &own, "#{session_name}"])
            .output()
            .expect("display-message");
        assert_eq!(
            String::from_utf8_lossy(&preferred.stdout).trim_end(),
            linked,
            "the bare id must resolve through the other session"
        );
        let out = session.capture_pane_at(&own, 20).expect("owned pane");
        assert!(out.contains("pane-id-marker"), "{out:?}");

        // Two links of one window in the same session list the pane twice.
        let relinked = crate::tmux::tmux_command()
            .args([
                "link-window",
                "-a",
                "-s",
                &format!("={name}:^"),
                "-t",
                &format!("={name}:"),
            ])
            .output()
            .expect("link-window");
        assert!(relinked.status.success(), "{relinked:?}");
        let out = session
            .capture_pane_at(&own, 20)
            .expect("twice-linked pane");
        assert!(out.contains("pane-id-marker"), "{out:?}");

        // The previous VT channel still holds the moved pane: it is rejected, not re-selected.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let _channel =
                crate::tmux::vt::register_live_target_for_test(&name, dir.path(), &moved);
            let (out, _) = forks(Some(&metadata), &session);
            assert!(
                out.contains("pane-id-marker"),
                "a moved pane held by a live channel falls back: {out:?}"
            );
        }
    }

    /// Pane metadata for a live agent pane: not dead, running the agent itself, so neither the
    /// dead-pane branch nor the stale-shell check spawns tmux behind the test.
    fn agent_pane_metadata(command: &str, window_activity: Option<i64>) -> tmux::PaneMetadata {
        tmux::PaneMetadata {
            server: None,
            session_id: "$42".into(),
            pane_id: "%42".into(),
            session_kind: None,
            tool_owner: crate::tmux::ToolPaneOwner::Unmarked,
            pane_dead: false,
            pane_current_command: Some(command.to_string()),
            pane_start_command_is_protected: false,
            pane_pid: None,
            first_window: true,
            pane_title: None,
            window_activity,
            window_size: None,
        }
    }

    /// [`agent_pane_metadata`] aimed at the spawned pane, so a capture reads the fixture.
    fn live_pane_metadata(
        session_name: &str,
        command: &str,
        window_activity: Option<i64>,
    ) -> tmux::PaneMetadata {
        let mut metadata = agent_pane_metadata(command, window_activity);
        metadata.pane_id = tmux::first_pane_id(session_name).expect("first pane id");
        metadata
    }

    fn set_hook_status_mtime(instance_id: &str, modified: std::time::SystemTime) {
        let status = crate::hooks::hook_status_dir(instance_id)
            .expect("hook dir")
            .join("status");
        std::fs::File::options()
            .write(true)
            .open(&status)
            .and_then(|file| file.set_modified(modified))
            .expect("rewrite the hook mtime");
    }

    fn write_hook_status(instance_id: &str, status: &str) {
        use std::os::unix::fs::PermissionsExt;
        let base = crate::hooks::hook_base_path();
        if !base.exists() {
            std::fs::create_dir_all(&base).expect("create hook base dir");
        }
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .expect("set hook base mode 0700");
        let dir = crate::hooks::hook_status_dir(instance_id).expect("hook dir");
        std::fs::create_dir_all(&dir).expect("create hook dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("set hook instance mode 0700");
        std::fs::write(dir.join("status"), status).expect("write status");
    }

    /// Install `rules` for `agent` under `profile` and return the registry
    /// guard that restores the profile's prior entries on drop.
    fn install_status_rules(
        profile: &str,
        agent: &str,
        rules: Vec<crate::session::config::StatusRule>,
    ) -> crate::tmux::status_rules::ProfileRegistryGuard {
        let guard = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry(agent.to_string())
            .or_default()
            .status_rules = rules;
        crate::tmux::status_rules::install_from_config(profile, &config);
        guard
    }

    /// the hookless path's precedence is that a profile's own `[[agents.<name>.status_rules]]`
    /// decide, and the manifest path applies it.
    #[test]
    #[serial_test::serial]
    fn configured_rules_outrank_a_fresh_legacy_hook() {
        const PROFILE: &str = "legacy-hook-rules-precedence-test";
        let _registry = install_status_rules(
            PROFILE,
            "kiro",
            vec![crate::session::config::StatusRule {
                status: crate::agents::HookStatus::Waiting,
                contains: Some("approve this?".to_string()),
                regex: None,
            }],
        );

        let mut inst = Instance::new("legacy-rules", "/tmp/legacy-rules");
        inst.source_profile = PROFILE.to_string();
        inst.tool = "kiro".to_string();
        inst.status = Status::Idle;
        assert!(
            !tmux::detect::has_manifest(&inst.tool),
            "fixture invariant: kiro must still be on the legacy hook path"
        );
        write_hook_status(&inst.id, "running");

        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let guard = crate::tmux::SessionCacheGuard::capture();
        guard.force_present(&[name.as_str()]);

        let metadata = agent_pane_metadata("kiro", None);
        inst.update_status_with_metadata_inner(Some(&metadata), None);
        crate::hooks::cleanup_hook_status_dir(&inst.id);

        assert_eq!(
            inst.status,
            Status::Idle,
            "configured rules must decide over a fresh `running` hook write"
        );
    }

    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn a_stale_running_hook_stays_running_without_a_pane_detector() {
        const PROFILE: &str = "stale-running-hook-detector-test";
        let _app = crate::session::test_support::isolate_app_dir();
        let (_base, _path, _tmp) = crate::hooks::test_support::BaseGuard::ready();

        for (tool, pane_command, want) in [
            ("detectorless-agent", "detectorless-agent", Status::Running),
            ("detectorless-agent", "bash", Status::Unknown),
            ("kiro", "kiro", Status::Unknown),
        ] {
            let _registry = install_status_rules(PROFILE, tool, Vec::new());

            let mut inst = Instance::new("stale-running", "/tmp/stale-running");
            inst.source_profile = PROFILE.to_string();
            inst.tool = tool.to_string();
            inst.command = tool.to_string();
            inst.status = Status::Running;
            write_hook_status(&inst.id, "running");
            set_hook_status_mtime(
                &inst.id,
                std::time::SystemTime::now()
                    - LEGACY_RUNNING_HOOK_MAX_AGE
                    - std::time::Duration::from_secs(1),
            );

            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);

            let metadata = agent_pane_metadata(pane_command, None);
            inst.update_status_with_metadata_inner(Some(&metadata), None);
            crate::hooks::cleanup_hook_status_dir(&inst.id);

            assert_eq!(inst.status, want, "{tool} in a {pane_command} pane");
        }
    }

    /// the legacy hook path cleared `last_error` unconditionally, so an `error` write landed a row
    /// on Error with no explanation to render and no `last_error` for the 30s error re-check
    /// throttle to key on.
    #[test]
    #[serial_test::serial]
    fn legacy_error_hook_keeps_an_explanation() {
        const PROFILE: &str = "legacy-hook-error-explanation-test";
        // An empty config under a profile of its own: no rules for kiro, so
        // this exercises the hook short-circuit rather than the rules path.
        let _registry = install_status_rules(PROFILE, "kiro", Vec::new());

        let mut inst = Instance::new("legacy-error", "/tmp/legacy-error");
        inst.source_profile = PROFILE.to_string();
        inst.tool = "kiro".to_string();
        inst.status = Status::Running;
        inst.last_error.clear();
        write_hook_status(&inst.id, "error");

        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let guard = crate::tmux::SessionCacheGuard::capture();
        guard.force_present(&[name.as_str()]);
        let metadata = agent_pane_metadata("kiro", None);

        inst.update_status_with_metadata_inner(Some(&metadata), None);
        assert_eq!(inst.status, Status::Error);
        assert!(
            inst.last_error.is_some(),
            "an Error hook must leave an explanation, which the error re-check \
             throttle also keys on"
        );

        // A standing explanation is the better one: it came from whatever
        // first diagnosed the failure.
        inst.last_error.set("agent crashed".to_string());
        inst.last_error_check = None;
        inst.update_status_with_metadata_inner(Some(&metadata), None);
        crate::hooks::cleanup_hook_status_dir(&inst.id);

        assert_eq!(inst.status, Status::Error);
        assert_eq!(inst.last_error.as_deref(), Some("agent crashed"));
    }

    /// A Terminal row whose command picks its own conversation beside AoE's can never start again,
    /// so a gone or ended pane says what happened to it and how to fix the command (#5829).
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn an_ended_pane_whose_restart_is_refused_names_the_remedy() {
        let (_base, _path, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let refused = |inst: &Instance, ended: &str| {
            format!(
                "{ended} Terminal view can't start this Session again: {}",
                Instance::command_selector_remedy(&inst.id)
            )
        };
        let conflicting = || {
            let mut inst = Instance::new("selector", "/tmp/selector");
            inst.tool = "claude".into();
            inst.command = "claude --resume external".into();
            inst.agent_session_id = Some("sid-aoe".into());
            inst.status = Status::Running;
            inst
        };
        let flag_removed = || {
            let mut inst = conflicting();
            inst.command = "claude".into();
            inst
        };
        let id_cleared = || {
            let mut inst = conflicting();
            inst.resume_intent = ResumeIntent::Cleared;
            inst
        };

        let mut latched = conflicting();
        let gone = refused(&latched, TMUX_SESSION_GONE_LEAD);
        {
            let _cache = force_session_absent();
            latched.update_status_with_metadata_inner(None, None);
            assert_eq!(latched.last_error.as_deref(), Some(gone.as_str()));
            for mut inst in [flag_removed(), id_cleared()] {
                inst.update_status_with_metadata_inner(None, None);
                assert_eq!(inst.status, Status::Error, "{}", inst.command);
                assert_eq!(
                    inst.last_error.as_deref(),
                    Some(TMUX_SESSION_GONE_ERROR),
                    "{}",
                    inst.command
                );
            }
        }

        // Once the last pane is gone the tmux server exits, so a later poll can't reach it. The
        // gone pane's explanation stays, so `aoe session wait` still sees the Session terminated,
        // and a switch to the structured view still clears it.
        {
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_unreachable();
            latched.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
            latched.update_status_with_metadata_inner(None, None);
            assert_eq!(latched.last_error.as_deref(), Some(gone.as_str()));
            assert!(is_terminated(
                latched.status,
                &latched.last_error,
                false,
                crate::tmux::SessionExistence::Unknown,
            ));
            latched.clear_stale_tmux_error();
            assert_eq!(latched.last_error.as_deref(), None);
        }

        // Inside the 30 s Error throttle, which spares tmux, the remedy still follows the command:
        // either fix drops it on the next poll, and undoing the fix names it again.
        {
            let mut mismatches = Vec::new();
            let remedies: [(&str, fn(&mut Instance)); 2] = [
                ("flag removed", |inst| inst.command = "claude".into()),
                ("AoE's id cleared", |inst| {
                    inst.resume_intent = ResumeIntent::Cleared
                }),
            ];
            for (absence, bare) in [
                (TmuxAbsence::Gone, TMUX_SESSION_GONE_ERROR),
                (TmuxAbsence::Unreachable, TMUX_SERVER_UNREACHABLE_ERROR),
            ] {
                for (fix, apply) in remedies {
                    let guard = crate::tmux::SessionCacheGuard::capture();
                    match absence {
                        TmuxAbsence::Gone => guard.force_present(&["aoe_some_other_session"]),
                        TmuxAbsence::Unreachable => guard.force_unreachable(),
                    }
                    let mut inst = conflicting();
                    let refused_by = (inst.command.clone(), inst.resume_intent.clone());
                    inst.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
                    inst.update_status_with_metadata_inner(None, None);
                    let named = inst.last_error.as_deref().map(str::to_owned);
                    let poll = |inst: &mut Instance| {
                        inst.last_error_check = Some(std::time::Instant::now());
                        inst.update_status_with_metadata_inner(None, None);
                        (
                            inst.last_error.as_deref().map(str::to_owned),
                            inst.last_error.absence(),
                        )
                    };
                    apply(&mut inst);
                    let fixed = poll(&mut inst);
                    (inst.command, inst.resume_intent) = refused_by;
                    let undone = poll(&mut inst);
                    let seen = (fixed, undone);
                    let want = (
                        (Some(bare.to_owned()), Some(absence)),
                        (named, Some(absence)),
                    );
                    if seen != want {
                        mismatches.push(format!("{absence:?}, {fix}: {seen:?}, want {want:?}"));
                    }
                }
            }
            assert!(mismatches.is_empty(), "{mismatches:#?}");
        }

        // No tmux server, as after the last pane ended, past the window that waits for one.
        {
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_unreachable();
            let mut inst = conflicting();
            inst.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
            inst.update_status_with_metadata_inner(None, None);
            assert_eq!(inst.status, Status::Error);
            let unreachable = refused(&inst, "The tmux server could not be reached.");
            assert_eq!(inst.last_error.as_deref(), Some(unreachable.as_str()));
        }

        // An agent that crashed in its pane: the pane's end leads, then the remedy. A live pane
        // explains nothing.
        for dead in [true, false] {
            let mut inst = conflicting();
            write_hook_status(&inst.id, "running");
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = tmux::PaneMetadata {
                pane_dead: dead,
                ..agent_pane_metadata("claude", None)
            };
            inst.update_status_with_metadata_inner(Some(&metadata), None);
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            if dead {
                assert_eq!(inst.status, Status::Error);
                let ended = refused(&inst, "The terminal ended.");
                assert_eq!(inst.last_error.as_deref(), Some(ended.as_str()));
            } else {
                assert_ne!(inst.status, Status::Error);
                assert_eq!(inst.last_error.as_deref(), None);
            }
        }

        // A live error the agent showed stays first when its pane then ends; a gone pane still
        // leads with that, so a later poll that can't reach tmux still reads it as terminated.
        let live = "API Error: 401";
        {
            let mut inst = conflicting();
            inst.status = Status::Error;
            inst.last_error.set(live);
            let _cache = force_session_absent();
            inst.update_status_with_metadata_inner(None, None);
            let gone = refused(&inst, &format!("{TMUX_SESSION_GONE_LEAD} {live}."));
            assert_eq!(inst.last_error.as_deref(), Some(gone.as_str()));
            drop(_cache);
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_unreachable();
            inst.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
            inst.update_status_with_metadata_inner(None, None);
            assert_eq!(inst.last_error.as_deref(), Some(gone.as_str()));
            assert!(is_terminated(
                inst.status,
                &inst.last_error,
                false,
                crate::tmux::SessionExistence::Unknown,
            ));
        }
        {
            let mut inst = conflicting();
            inst.status = Status::Error;
            inst.last_error.set(live);
            write_hook_status(&inst.id, "running");
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = tmux::PaneMetadata {
                pane_dead: true,
                ..agent_pane_metadata("claude", None)
            };
            inst.update_status_with_metadata_inner(Some(&metadata), None);
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            let dead = refused(&inst, &format!("{live}."));
            assert_eq!(inst.last_error.as_deref(), Some(dead.as_str()));
        }

        // A pane tmux shows again drops its latch, so the pane explains itself: an Error it
        // reports gets its own explanation, and a refused restart's remedy follows how it ended.
        // Every case runs before the assertion, so each one shows on its own.
        {
            const PROFILE: &str = "pane-back-hook-test";
            let _registry = install_status_rules(PROFILE, "kiro", Vec::new());
            let kiro = || {
                let mut inst = Instance::new("pane-back", "/tmp/pane-back");
                inst.source_profile = PROFILE.to_string();
                inst.tool = "kiro".into();
                inst.status = Status::Running;
                inst
            };
            let mut mismatches = Vec::new();
            for (label, mut inst, agent, hook, dead) in [
                ("an Error the pane reports", kiro(), "kiro", "error", false),
                (
                    "a refused row whose pane ended",
                    conflicting(),
                    "claude",
                    "running",
                    true,
                ),
            ] {
                let want = if dead {
                    refused(&inst, "The terminal ended.")
                } else {
                    summarize_error_from_pane("")
                };
                {
                    let _cache = force_session_absent();
                    inst.update_status_with_metadata_inner(None, None);
                }
                assert_eq!(
                    inst.last_error.absence(),
                    Some(TmuxAbsence::Gone),
                    "{label}"
                );
                inst.last_error_check = None;
                write_hook_status(&inst.id, hook);
                let name = tmux::Session::generate_name(&inst.id, &inst.title);
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_present(&[name.as_str()]);
                let metadata = tmux::PaneMetadata {
                    pane_dead: dead,
                    ..agent_pane_metadata(agent, None)
                };
                inst.update_status_with_metadata_inner(Some(&metadata), None);
                crate::hooks::cleanup_hook_status_dir(&inst.id);
                let seen = (
                    inst.status,
                    inst.last_error.as_deref().map(str::to_owned),
                    inst.last_error.absence(),
                );
                let expected = (Status::Error, Some(want), None);
                if seen != expected {
                    mismatches.push(format!("{label}: {seen:?}, want {expected:?}"));
                }
            }
            assert!(mismatches.is_empty(), "{mismatches:#?}");
        }

        // A live pane's Error hook keeps the pane's own explanation. A `detect_as` alias whose
        // target has no manifest (kiro) takes such a row down the hook path.
        {
            const PROFILE: &str = "selector-alias-hook-test";
            let _registry = install_status_rules(PROFILE, "kiro", Vec::new());
            let mut inst = conflicting();
            inst.source_profile = PROFILE.to_string();
            inst.detect_as = "kiro".to_string();
            assert!(!crate::tmux::detect::has_manifest("kiro"));
            assert!(inst.command_selector_refuses_launch());
            write_hook_status(&inst.id, "error");
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = agent_pane_metadata("claude", None);
            inst.update_status_with_metadata_inner(Some(&metadata), None);
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            assert_eq!(inst.status, Status::Error);
            assert_eq!(
                inst.last_error.as_deref(),
                Some(summarize_error_from_pane("").as_str())
            );
        }

        // tmux confirming the pane gone marks the explanation already recorded as that absence,
        // whether it names the remedy or not, so a later unreachable poll still reads the Session
        // as terminated; a pane tmux shows again drops it. A Gone recorded before the row started
        // refusing stays Gone. Every row runs before the assertion.
        {
            let terminated = |inst: &Instance| {
                is_terminated(
                    inst.status,
                    &inst.last_error,
                    false,
                    crate::tmux::SessionExistence::Unknown,
                )
            };
            let poll_absent = |inst: &mut Instance| {
                inst.last_error_check = None;
                let _cache = force_session_absent();
                inst.update_status_with_metadata_inner(None, None);
            };
            let poll_unreachable = |inst: &mut Instance| {
                inst.last_error_check = None;
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_unreachable();
                inst.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
                inst.update_status_with_metadata_inner(None, None);
            };
            let mut mismatches = Vec::new();
            let mut check = |label: &str, inst: &Instance, want: Option<String>, gone: bool| {
                let seen = (
                    inst.last_error.as_deref().map(str::to_owned),
                    inst.last_error.absence() == Some(TmuxAbsence::Gone),
                    terminated(inst),
                );
                if seen != (want.clone(), gone, gone) {
                    mismatches.push(format!("{label}: {seen:?}, want {:?}", (want, gone, gone)));
                }
            };

            // 4660778712: dead, then absent, then unreachable.
            let mut ended = conflicting();
            write_hook_status(&ended.id, "running");
            let name = tmux::Session::generate_name(&ended.id, &ended.title);
            {
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_present(&[name.as_str()]);
                let metadata = tmux::PaneMetadata {
                    pane_dead: true,
                    ..agent_pane_metadata("claude", None)
                };
                ended.update_status_with_metadata_inner(Some(&metadata), None);
            }
            crate::hooks::cleanup_hook_status_dir(&ended.id);
            let text = refused(&ended, "The terminal ended.");
            check("dead", &ended, Some(text.clone()), false);
            poll_absent(&mut ended);
            check("dead, then absent", &ended, Some(text.clone()), true);
            poll_unreachable(&mut ended);
            check("dead, absent, then unreachable", &ended, Some(text), true);

            // Katie's widening: a row that doesn't refuse keeps its own error, now as gone.
            let mut plain = flag_removed();
            plain.status = Status::Error;
            plain.last_error.set(live);
            poll_absent(&mut plain);
            check(
                "a plain error, then absent",
                &plain,
                Some(live.to_owned()),
                true,
            );
            poll_unreachable(&mut plain);
            check(
                "a plain error, absent, then unreachable",
                &plain,
                Some(live.to_owned()),
                true,
            );
            // The outside-diff comment on :205: that kept error then leads the remedy, after the
            // gone lead, once the row starts refusing.
            plain.command = conflicting().command;
            poll_absent(&mut plain);
            check(
                "a plain error, gone, then refusing",
                &plain,
                Some(refused(
                    &plain,
                    &format!("{TMUX_SESSION_GONE_LEAD} {live}."),
                )),
                true,
            );

            // 4660763979: a published launch refusal, then absent, then the pane back.
            let mut handoff = conflicting();
            handoff.status = Status::Error;
            handoff
                .last_error
                .set(refused(&handoff, "The terminal ended."));
            poll_absent(&mut handoff);
            let published = refused(&handoff, "The terminal ended.");
            check(
                "handoff refusal, then absent",
                &handoff,
                Some(published),
                true,
            );
            handoff.last_error_check = None;
            write_hook_status(&handoff.id, "running");
            let name = tmux::Session::generate_name(&handoff.id, &handoff.title);
            {
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_present(&[name.as_str()]);
                handoff.update_status_with_metadata_inner(
                    Some(&agent_pane_metadata("claude", None)),
                    None,
                );
            }
            crate::hooks::cleanup_hook_status_dir(&handoff.id);
            check(
                "handoff refusal, absent, then the pane back",
                &handoff,
                None,
                false,
            );

            // 4660763983: gone before the row refused, then refusing, then unreachable.
            let mut edited = flag_removed();
            poll_absent(&mut edited);
            check(
                "gone",
                &edited,
                Some(TMUX_SESSION_GONE_ERROR.to_owned()),
                true,
            );
            edited.command = conflicting().command;
            poll_unreachable(&mut edited);
            check(
                "gone, then refusing and unreachable",
                &edited,
                Some(refused(&edited, TMUX_SESSION_GONE_LEAD)),
                true,
            );

            // Either remedy applied: the next poll drops it and keeps what ended the pane.
            let mut cleared = conflicting();
            poll_absent(&mut cleared);
            cleared.resume_intent = ResumeIntent::Cleared;
            poll_absent(&mut cleared);
            check(
                "refused and gone, then AoE's id cleared",
                &cleared,
                Some(TMUX_SESSION_GONE_ERROR.to_owned()),
                true,
            );
            let mut unflagged = conflicting();
            unflagged.status = Status::Error;
            unflagged.last_error.set(live);
            poll_absent(&mut unflagged);
            unflagged.command = flag_removed().command;
            poll_absent(&mut unflagged);
            check(
                "a live error, refused and gone, then the flag removed",
                &unflagged,
                Some(format!("{TMUX_SESSION_GONE_LEAD} {live}.")),
                true,
            );
            unflagged.command = conflicting().command;
            poll_absent(&mut unflagged);
            check(
                "a live error, refused and gone, the flag removed, then back",
                &unflagged,
                Some(refused(
                    &unflagged,
                    &format!("{TMUX_SESSION_GONE_LEAD} {live}."),
                )),
                true,
            );

            // 4660985739: unreachable, then absent. Under its own latch the unreachable lead
            // becomes the gone one, keeping any diagnostic and the remedy once.
            let mut refusing = conflicting();
            poll_unreachable(&mut refusing);
            poll_absent(&mut refusing);
            check(
                "refused, unreachable, then absent",
                &refusing,
                Some(refused(&refusing, TMUX_SESSION_GONE_LEAD)),
                true,
            );
            let mut diagnosed = conflicting();
            diagnosed.status = Status::Error;
            diagnosed.last_error.set(live);
            poll_unreachable(&mut diagnosed);
            poll_absent(&mut diagnosed);
            check(
                "a live error, refused, unreachable, then absent",
                &diagnosed,
                Some(refused(
                    &diagnosed,
                    &format!("{TMUX_SESSION_GONE_LEAD} {live}."),
                )),
                true,
            );
            let mut lost = flag_removed();
            poll_unreachable(&mut lost);
            poll_absent(&mut lost);
            check(
                "unreachable, then absent",
                &lost,
                Some(TMUX_SESSION_GONE_ERROR.to_owned()),
                true,
            );
            // Printed text that reads like the lead carries no latch, so it stays as written.
            let printed = format!("{TMUX_SERVER_UNREACHABLE_LEAD} retrying in 5s");
            let mut echoed = flag_removed();
            echoed.status = Status::Error;
            echoed.last_error.set(printed.as_str());
            poll_absent(&mut echoed);
            check(
                "printed unreachable text, then absent",
                &echoed,
                Some(printed.clone()),
                true,
            );
            // Kept as the pane printed it, so none of it is taken for AoE's lead.
            echoed.command = conflicting().command;
            poll_absent(&mut echoed);
            check(
                "printed unreachable text, gone, then refusing",
                &echoed,
                Some(refused(
                    &echoed,
                    &format!("{TMUX_SESSION_GONE_LEAD} {printed}."),
                )),
                true,
            );
            assert!(mismatches.is_empty(), "{mismatches:#?}");
        }

        // What ended the pane leads, then the remedy: the adapter's diagnostic when it saw one.
        for (diagnostic, sentence) in [
            (None, "The terminal ended."),
            (Some("API Error: 401"), "API Error: 401."),
            (Some("Login expired."), "Login expired."),
        ] {
            assert_eq!(ended_sentence(diagnostic), sentence);
        }

        // Without a hook, a pane that ended goes through detection, which reads its last frame as
        // Idle, and gets the same explanation.
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let home = crate::session::test_support::isolate_app_dir();
        let frame = home.path().join("idle.txt");
        std::fs::write(&frame, format!("{}turn over\n", "\n".repeat(150))).expect("write frame");
        for (mut inst, remedy) in [(conflicting(), true), (flag_removed(), false)] {
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&frame)));
            assert!(
                wait_for_pane(&name, "turn over"),
                "idle frame never painted"
            );
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = tmux::PaneMetadata {
                pane_dead: true,
                ..agent_pane_metadata("claude", None)
            };
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
            assert_eq!(inst.status, Status::Error, "{}", inst.command);
            let ended = refused(&inst, "The terminal ended.");
            assert_eq!(
                inst.last_error.as_deref() == Some(ended.as_str()),
                remedy,
                "{}: {:?}",
                inst.command,
                inst.last_error
            );
        }

        // 4664722975: every return before the remedy reconcile. Either remedy applied drops the
        // remedy on a poll that reuses the last verdict, and on one that reads an agent-owned
        // viewer, and undoing it names the remedy again on the next such poll. Each case first
        // shows its return taken with the remedy still named. A pane back at a shell prompt ended
        // too, though tmux reports it alive; only a row whose selector is in its arguments gets
        // there, since a command naming one is an override, which never reads as a stale shell.
        let viewer = home.path().join("viewer.txt");
        std::fs::write(
            &viewer,
            format!(
                "{}showing detailed transcript · ctrl+o to toggle\n",
                "\n".repeat(150)
            ),
        )
        .expect("write viewer");
        let prompt = home.path().join("prompt.txt");
        std::fs::write(
            &prompt,
            format!("{}turn over\nuser@host:~$\n", "\n".repeat(150)),
        )
        .expect("write prompt");
        let mut mismatches = Vec::new();
        let before = crate::time::Timestamp::now().as_unix_secs() - 100;
        let remedies: [(&str, fn(&mut Instance)); 2] = [
            ("flag removed", |inst| {
                inst.command = "claude".into();
                inst.extra_args.clear();
            }),
            ("AoE's id cleared", |inst| {
                inst.resume_intent = ResumeIntent::Cleared
            }),
        ];
        for ((label, rule, ended_by), (fix, apply)) in [
            ("unchanged screen", "screen_unchanged", "dead"),
            ("agent-owned viewer", "transcript_viewer", "dead"),
            ("shell prompt", "screen_unchanged", "shell"),
        ]
        .into_iter()
        .flat_map(|case| remedies.map(|remedy| (case, remedy)))
        {
            let mut inst = conflicting();
            if ended_by == "shell" {
                inst.command = "claude".into();
                inst.extra_args = "--resume external".into();
            }
            let refused_by = (
                inst.command.clone(),
                inst.extra_args.clone(),
                inst.resume_intent.clone(),
            );
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let shown = format!("{name}_shown");
            let painted = if ended_by == "shell" { &prompt } else { &frame };
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(painted)));
            let _shown = spawn_pane(&shown, &format!("cat {}; sleep 300", shell_quote(&viewer)));
            assert!(wait_for_pane(&name, "turn over"), "{label}: never painted");
            assert!(
                wait_for_pane(&shown, "showing detailed transcript"),
                "{label}: viewer never painted"
            );
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str(), shown.as_str()]);
            let ended_at = |activity| match ended_by {
                "shell" => agent_pane_metadata("bash", Some(activity)),
                _ => tmux::PaneMetadata {
                    pane_dead: true,
                    ..agent_pane_metadata("claude", Some(activity))
                },
            };
            // The viewer's polls each see a new activity second, so none reuses the cache.
            let (pane, at): (&str, fn(i64, i64) -> i64) = if rule == "screen_unchanged" {
                (name.as_str(), |before, _| before)
            } else {
                (shown.as_str(), |before, step| before + step)
            };
            let poll = |inst: &mut Instance, pane: &str, activity| {
                inst.update_status_with_metadata_inner(Some(&ended_at(activity)), Some(pane));
                (
                    inst.status,
                    inst.last_error.as_deref().map(str::to_owned),
                    inst.detection.rule,
                )
            };
            poll(&mut inst, &name, before);
            let named = refused(&inst, "The terminal ended.");
            let taken = poll(&mut inst, pane, at(before, 1));
            if taken != (Status::Error, Some(named.clone()), Some(rule)) {
                mismatches.push(format!("{label}, {fix}, still refused: {taken:?}"));
            }
            apply(&mut inst);
            let seen = poll(&mut inst, pane, at(before, 2));
            let want = (
                Status::Error,
                Some("The terminal ended.".to_owned()),
                Some(rule),
            );
            if seen != want {
                mismatches.push(format!("{label}, {fix}: {seen:?}, want {want:?}"));
            }
            (inst.command, inst.extra_args, inst.resume_intent) = refused_by;
            let restored = poll(&mut inst, pane, at(before, 3));
            let want = (Status::Error, Some(named), Some(rule));
            if restored != want {
                mismatches.push(format!(
                    "{label}, {fix} undone: {restored:?}, want {want:?}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");

        // The outside-diff comment on :387: a hookless pane whose tmux server went away and came
        // back, its screen unchanged throughout, gets a status read from a fresh capture rather
        // than an Error with nothing to explain it. The stuck Error predates #5930, which emptied
        // its explanation.
        {
            let mut inst = flag_removed();
            // Idle already, so the first read publishes without waiting to be confirmed.
            inst.status = Status::Idle;
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&frame)));
            assert!(
                wait_for_pane(&name, "turn over"),
                "idle frame never painted"
            );
            let metadata = agent_pane_metadata("claude", Some(before));
            let present = |inst: &mut Instance| {
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_present(&[name.as_str()]);
                inst.last_error_check = None;
                inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
                (
                    inst.status,
                    inst.last_error.as_deref().map(str::to_owned),
                    inst.detection.rule,
                )
            };
            present(&mut inst);
            let (live, explained, rule) = present(&mut inst);
            assert_eq!(rule, Some("screen_unchanged"), "the cache must be in play");
            {
                let guard = crate::tmux::SessionCacheGuard::capture();
                guard.force_unreachable();
                inst.unknown_since = Some(std::time::Instant::now() - Duration::from_secs(60));
                inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
            }
            assert_eq!(
                inst.last_error.as_deref(),
                Some(TMUX_SERVER_UNREACHABLE_ERROR)
            );
            let (status, error, rule) = present(&mut inst);
            assert_ne!(rule, Some("screen_unchanged"), "tmux back must recapture");
            assert_eq!((status, &error), (live, &explained));
            assert!(status != Status::Error || error.is_some(), "{error:?}");
        }

        // What a dead pane printed leads the remedy: with a hook (4660763982), and on the
        // hand-written detector path a `detect_as` alias without a manifest takes (4660763985).
        const PROFILE: &str = "selector-dead-pane-test";
        let _registry = install_status_rules(
            PROFILE,
            "kiro",
            vec![crate::session::config::StatusRule {
                status: crate::agents::HookStatus::Idle,
                contains: Some("turn over".to_string()),
                regex: None,
            }],
        );
        let printed = home.path().join("printed.txt");
        std::fs::write(&printed, "API Error: 401\nturn over\n").expect("write printed");
        let mut mismatches = Vec::new();
        for (label, hooked) in [("hooked", true), ("detect_as kiro, hookless", false)] {
            let mut inst = conflicting();
            if !hooked {
                inst.source_profile = PROFILE.to_string();
                inst.detect_as = "kiro".to_string();
            }
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&printed)));
            assert!(wait_for_pane(&name, "turn over"), "{label}: never painted");
            if hooked {
                write_hook_status(&inst.id, "running");
            }
            let guard = crate::tmux::SessionCacheGuard::capture();
            guard.force_present(&[name.as_str()]);
            let metadata = tmux::PaneMetadata {
                pane_dead: true,
                ..agent_pane_metadata("claude", None)
            };
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
            crate::hooks::cleanup_hook_status_dir(&inst.id);
            let want = (Status::Error, Some(refused(&inst, "API Error: 401.")));
            let seen = (inst.status, inst.last_error.as_deref().map(str::to_owned));
            if seen != want {
                mismatches.push(format!("{label}: {seen:?}, want {want:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    #[test]
    #[serial_test::serial]
    fn hooked_pane_death_replaces_live_error_evidence_on_public_session_response() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("hooked-pane-error", "/tmp/hooked-pane-error");
        inst.tool = "settl".into();
        inst.status = Status::Running;
        inst.agent_session_id = Some("native-history".into());
        inst.lifecycle_generation = 7;
        inst.last_error.set("earlier operation failed");
        inst.record_terminal_error(
            ErrorEvidenceSource::TerminalText,
            RuntimeEvidence::PaneAlive,
        );
        write_hook_status(&inst.id, "running");
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[&name]);
        let mut metadata = agent_pane_metadata("settl", None);
        metadata.pane_dead = true;
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&name));
        crate::hooks::cleanup_hook_status_dir(&inst.id);
        assert_eq!(inst.status, Status::Error);
        assert_eq!(inst.last_error.as_deref(), Some("earlier operation failed"));
        assert_eq!(inst.agent_session_id.as_deref(), Some("native-history"));
        let response = crate::server::api::sessions::session_response_from_instance(&inst);
        let public: crate::daemon::SessionResponse =
            serde_json::from_value(serde_json::to_value(response).unwrap()).unwrap();
        let evidence = public
            .last_error_evidence
            .expect("runtime evidence crosses the session wire");
        assert_eq!(
            evidence.runtime,
            RuntimeEvidence::PaneExited { exit_code: None }
        );
        assert_eq!(evidence.source, ErrorEvidenceSource::TmuxObservation);
        assert_eq!(evidence.origin, None);
        assert_eq!(evidence.retryable, None);
        assert_eq!(
            evidence.generation,
            Some(ErrorEvidenceGeneration::TerminalLifecycle(7))
        );
        let stored = serde_json::to_value(&inst).unwrap();
        assert!(stored.get("last_error").is_none());
        assert!(stored.get("last_error_evidence").is_none());
    }

    /// A turn's running and idle frames can share tmux's activity second.
    #[test]
    #[serial_test::serial]
    fn idle_frame_sharing_an_activity_second_is_still_observed() {
        let home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let mut inst = Instance::new("aoe_test_3624_activity", "/tmp");
        inst.tool = "claude".into();
        inst.view = crate::session::View::Terminal;

        // The idle frame has no visible completion witness.
        let dir = home.path().join("frames");
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let running_file = dir.join("running.txt");
        let idle_file = dir.join("idle.txt");
        let marker = dir.join("marker");
        std::fs::write(&running_file, "\u{2736} Working\u{2026} (5s)\n").expect("write running");
        std::fs::write(&idle_file, format!("{}turn over\n", "\n".repeat(150))).expect("write idle");

        let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
        // The marker file is the test's clock: the pane holds the running frame until it appears.
        let launch = format!(
            "cat {}; until [ -f {} ]; do sleep 0.05; done; cat {}; sleep 300",
            shell_quote(&running_file),
            shell_quote(&marker),
            shell_quote(&idle_file),
        );
        let _guard = spawn_pane(&session_name, &launch);
        assert!(
            wait_for_pane(&session_name, "Working"),
            "running frame never painted"
        );

        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session_name.as_str()]);

        // Presence TTL is not the activity clock under test.
        let poll = |inst: &mut Instance, activity: Option<i64>| {
            cache.force_present(&[session_name.as_str()]);
            let metadata = live_pane_metadata(&session_name, "claude", activity);
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        };

        // The activity value both frames share. tmux stamps it in whichever second the output
        // landed in, which is the second this first capture is taken in.
        poll(&mut inst, Some(0));
        assert_eq!(inst.status, Status::Running, "running frame must be seen");
        let shared = inst
            .detection
            .captured_at
            .expect("capture stamps its second");
        inst.detection.activity = Some(shared);

        std::fs::File::create(&marker).expect("touch marker");
        assert!(
            wait_for_pane(&session_name, "turn over"),
            "idle frame never painted"
        );

        poll(&mut inst, Some(shared));
        assert_eq!(
            inst.status,
            Status::Running,
            "an unwitnessed Idle waits one poll before it publishes"
        );
        assert_eq!(
            inst.detection.pending,
            Some(Status::Idle),
            "idle frame was not proposed; detection {:?}; pane {:?}",
            inst.detection,
            tmux::Session::from_name(&session_name).capture_pane(50)
        );

        poll(&mut inst, Some(shared));

        assert_eq!(
            inst.status,
            Status::Idle,
            "the confirming poll must publish the idle the final frame showed"
        );
    }

    /// One-shot readers must publish an unwitnessed Idle without a confirming poll.
    #[test]
    #[serial_test::serial]
    fn a_single_observation_publishes_an_unwitnessed_idle() {
        let home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        let mut polled = Instance::new("aoe_test_3712_polled", "/tmp");
        polled.tool = "claude".into();
        polled.view = crate::session::View::Terminal;

        // A parked Claude prompt carrying half-typed text.
        let pane = "earlier output\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\u{276f} half typed prompt\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n  \u{23f5}\u{23f5} auto mode on (shift+tab to cycle)\n";
        let pane_file = home.path().join("pane.txt");
        std::fs::write(&pane_file, pane).expect("write pane fixture");

        let session_name = tmux::Session::generate_name(&polled.id, &polled.title);
        let _guard = spawn_pane(
            &session_name,
            &format!("cat {}; sleep 300", shell_quote(&pane_file)),
        );
        let painted = wait_for_pane(&session_name, "half typed prompt");
        assert!(painted, "parked prompt never painted into the tmux pane");

        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session_name.as_str()]);
        let metadata = live_pane_metadata(&session_name, "claude", None);

        // Both rows come off disk on `Running`, which is what the CLI reads.
        polled.status = Status::Running;
        cache.force_present(&[session_name.as_str()]);
        polled.update_status_with_metadata(Some(&metadata), Some(&session_name));
        assert_eq!(
            polled.status,
            Status::Running,
            "a repeating poller holds an unwitnessed Idle for the poll that agrees"
        );
        assert_eq!(polled.detection.pending, Some(Status::Idle));
        assert_eq!(polled.agent_mode.as_deref(), Some("auto mode on"));

        // The same screen once Claude has exited to a shell: the footer is history.
        let mut exited = Instance::new("aoe_test_3712_exited", "/tmp");
        exited.tool = "claude".into();
        exited.view = crate::session::View::Terminal;
        exited.status = Status::Running;
        exited.agent_mode = Some("auto mode on".into());
        let mut shell = live_pane_metadata(&session_name, "bash", None);
        shell.pane_start_command_is_protected = false;
        cache.force_present(&[session_name.as_str()]);
        exited.update_status_with_metadata(Some(&shell), Some(&session_name));
        assert_eq!(exited.agent_mode, None, "a stale shell shows no mode");

        // A one-shot reader starts from a bare disk load: no proposal on
        // record, and none it can ever meet.
        let mut once = Instance::new("aoe_test_3712_once", "/tmp");
        once.tool = "claude".into();
        once.view = crate::session::View::Terminal;
        once.status = Status::Running;
        cache.force_present(&[session_name.as_str()]);
        once.update_status_once(Some(&metadata), Some(&session_name));
        assert_eq!(
            once.status,
            Status::Idle,
            "one observation is all this caller gets, so its proposal decides (#3712)"
        );
        assert_eq!(once.detection.pending, None);
    }

    #[test]
    #[serial_test::serial]
    fn omp_pinned_error_keeps_provider_diagnostic_above_plugin_rows() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        const PROVIDER_ERROR: &str = "Provider rejected this request: quota exceeded";
        const WRAPPED_CAPTION: &str = " Dismissed when you\n send your next\n message.";
        const MULTILINE_ERROR: &str =
            "Provider rejected this request:\n  quota exceeded\n\n  retry after reset\n  account remains blocked";
        for (message, caption, footer_rows) in [
            (
                PROVIDER_ERROR,
                " Dismissed when you send your next message.",
                12,
            ),
            (PROVIDER_ERROR, WRAPPED_CAPTION, 12),
            (PROVIDER_ERROR, WRAPPED_CAPTION, 16),
            (MULTILINE_ERROR, WRAPPED_CAPTION, 12),
            (
                PROVIDER_ERROR,
                " Dismissed when you send your next message.",
                0,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pane_file = dir.path().join("pane.txt");
            let footer = if footer_rows == 0 {
                String::new()
            } else {
                format!("{}PLUGIN_READY\n", "PLUGIN\n".repeat(footer_rows - 1))
            };
            let pane = format!(
                "--------------------\n {message}\n{caption}\n--------------------\n\n\
                 ╭── pi > model ──╮\n╰────────────────╯\n{footer}"
            );
            std::fs::write(&pane_file, pane).unwrap();

            let mut inst = Instance::new("aoe_test_omp_error_diagnostic", "/tmp");
            inst.tool = "omp".to_owned();
            inst.source_profile = format!("omp-error-diagnostic-{}", inst.id);
            inst.status = Status::Running;
            let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _guard = spawn_pane(
                &session_name,
                &format!("cat {}; exec sleep 300", shell_quote(&pane_file)),
            );
            let ready = if footer_rows == 0 {
                "╰────────────────╯"
            } else {
                "PLUGIN_READY"
            };
            assert!(
                wait_for_pane(&session_name, ready),
                "error pane never painted: footer_rows={footer_rows}, caption={caption:?}"
            );
            let cache = crate::tmux::SessionCacheGuard::capture();
            cache.force_present(&[session_name.as_str()]);
            let mut metadata = live_pane_metadata(&session_name, "omp", None);
            metadata.pane_pid = tmux::Session::from_name(&session_name).get_pane_pid();
            assert!(
                metadata.pane_pid.is_some(),
                "the live pane has positive process evidence"
            );
            inst.agent_session_id = Some("durable-history".into());
            inst.lifecycle_generation = 4;
            metadata.pane_title = Some(String::new());

            inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));

            assert_eq!(
                inst.status,
                Status::Error,
                "footer_rows={footer_rows}, caption={caption:?}"
            );
            assert_eq!(
                inst.last_error.as_deref(),
                Some(message),
                "footer_rows={footer_rows}, caption={caption:?}"
            );
            let evidence = inst.last_error_evidence.expect("terminal error metadata");
            assert_eq!(evidence.source, ErrorEvidenceSource::TerminalText);
            assert_eq!(evidence.runtime, RuntimeEvidence::PaneAlive);
            assert_eq!(
                evidence.generation,
                Some(ErrorEvidenceGeneration::TerminalLifecycle(4))
            );
            assert_eq!(evidence.origin, None);
            assert_eq!(evidence.retryable, None);
            assert_eq!(inst.agent_session_id.as_deref(), Some("durable-history"));
            assert!(inst.resume_probe_failed_sid.is_none());
            inst.last_error
                .set("Earlier failure remains latched".to_owned());
            inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
            assert_eq!(
                inst.last_error.as_deref(),
                Some("Earlier failure remains latched"),
                "an existing explanation survives another Error observation"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn omp_newer_activity_and_dialog_clear_retained_error_diagnostics() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        for (current, expected, footer_rows) in [
            (
                " ⠋ Auto server compaction…\n pi > model\n╰─",
                Status::Running,
                11,
            ),
            (
                "╭─ Tool approval ─────╮\n│ ❯ Approve │\n│   Deny │\n\
                 │ up/down navigate enter select esc cancel │\n╰─────────────────────╯",
                Status::Waiting,
                11,
            ),
            ("Retrying (1/3) in 2s…", Status::Running, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pane_file = dir.path().join("pane.txt");
            std::fs::write(
                &pane_file,
                format!(
                    "--------------------\n Provider request denied\n\
                     Dismissed when you send your next message.\n--------------------\n\n\
                     {current}\n{}PLUGIN_READY\n",
                    "PLUGIN\n".repeat(footer_rows)
                ),
            )
            .unwrap();
            let mut inst = Instance::new("aoe_test_omp_error_cleared", "/tmp");
            inst.tool = "omp".to_owned();
            inst.source_profile = format!("omp-error-cleared-{}", inst.id);
            inst.status = Status::Error;
            inst.last_error
                .set("Earlier provider request denied".to_owned());
            let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
            let _guard = spawn_pane(
                &session_name,
                &format!("cat {}; exec sleep 300", shell_quote(&pane_file)),
            );
            assert!(wait_for_pane(&session_name, "PLUGIN_READY"));
            let cache = crate::tmux::SessionCacheGuard::capture();
            cache.force_present(&[session_name.as_str()]);
            let mut metadata = live_pane_metadata(&session_name, "omp", None);
            metadata.pane_title = Some(String::new());

            inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));

            assert_eq!(inst.status, expected, "{current}");
            assert_eq!(inst.last_error.as_deref(), None, "{current}");
            assert!(
                inst.last_error_evidence.is_none(),
                "new activity retires heuristic error evidence"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn omp_prompt_history_retains_status_but_not_stale_ownership() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pane_file = dir.path().join("history.txt");
        std::fs::write(
            &pane_file,
            "\
╭─ History ──────────────────────╮
│                                │
│ >                              │
│                                │
│ ❯ previous prompt              │
│                                │
│ ↑/↓ navigate · ⏎ select · ⎋ cancel │
│                                │
╰────────────────────────────────╯
HISTORY_READY",
        )
        .unwrap();
        let mut inst = Instance::new("aoe_test_omp_history", "/tmp");
        inst.tool = "omp".to_owned();
        inst.source_profile = format!("omp-history-{}", inst.id);
        let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _guard = spawn_pane(
            &session_name,
            &format!("cat {}; exec sleep 300", shell_quote(&pane_file)),
        );
        assert!(wait_for_pane(&session_name, "HISTORY_READY"));
        let cache = crate::tmux::SessionCacheGuard::capture();
        let poll = |inst: &mut Instance, metadata: &tmux::PaneMetadata| {
            cache.force_present(&[session_name.as_str()]);
            inst.update_status_with_metadata_inner(Some(metadata), Some(&session_name));
        };
        let mut metadata = live_pane_metadata(&session_name, "omp", None);
        metadata.pane_title = Some(String::new());
        for status in [
            Status::Idle,
            Status::Running,
            Status::Waiting,
            Status::Error,
        ] {
            inst.status = status;
            if status == Status::Error {
                inst.last_error.set("Provider denied request");
            } else {
                inst.last_error.clear();
            }
            let diagnostic = inst.last_error.clone();
            for _ in 0..2 {
                poll(&mut inst, &metadata);
                assert_eq!(inst.status, status);
                assert_eq!(inst.last_error, diagnostic);
            }
        }
        inst.status = Status::Running;
        inst.last_error.clear();
        metadata.pane_current_command = Some("bash".to_owned());
        poll(&mut inst, &metadata);
        poll(&mut inst, &metadata);
        assert_eq!(
            inst.status,
            Status::Idle,
            "history cannot retain Running after ownership loss"
        );
        inst.last_error.clear();
        metadata.pane_start_command_is_protected = true;
        inst.status = Status::Waiting;
        poll(&mut inst, &metadata);
        assert_eq!(
            inst.status,
            Status::Waiting,
            "a live protected wrapper owns history"
        );
        metadata.pane_dead = true;
        poll(&mut inst, &metadata);
        assert_eq!(
            inst.status,
            Status::Error,
            "history cannot hide a dead pane"
        );
    }

    #[test]
    #[serial_test::serial]
    fn omp_title_only_transitions_and_ownership_loss_do_not_reuse_cached_status() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pane_file = dir.path().join("pane.txt");
        std::fs::write(&pane_file, "OMP_CAPTURE_READY\n$ ").unwrap();
        let mut inst = Instance::new("aoe_test_omp_cues", "/tmp");
        inst.tool = "omp".to_owned();
        inst.source_profile = format!("omp-cues-{}", inst.id);
        let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _guard = spawn_pane(
            &session_name,
            &format!("cat {}; exec sleep 300", shell_quote(&pane_file)),
        );
        assert!(wait_for_pane(&session_name, "OMP_CAPTURE_READY"));
        assert!(crate::tmux::tmux_command()
            .args(["select-pane", "-t", &session_name, "-T", "π / Task"])
            .status()
            .unwrap()
            .success());
        let cache = crate::tmux::SessionCacheGuard::capture_restore_only();
        cache.force_present(&[&session_name]);
        inst.update_status_once(None, Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Running,
            "metadata-free readers fetch the title"
        );

        let mut metadata = live_pane_metadata(&session_name, "omp", Some(1));
        metadata.pane_title = Some("π: Task".to_owned());
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Running,
            "unwitnessed idle needs confirmation"
        );
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(inst.status, Status::Idle);

        metadata.pane_title = Some("π ⠋ Task".to_owned());
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Running,
            "title-only work invalidates cached idle"
        );
        metadata.pane_title = Some(String::new());
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(inst.status, Status::Running);
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Idle,
            "losing a title invalidates cached running"
        );

        metadata.pane_title = Some("π ⠋ Task".to_owned());
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(inst.status, Status::Running);
        metadata.pane_current_command = Some("bash".to_owned());
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Error,
            "a stale title cannot own a bare shell"
        );

        metadata.pane_start_command_is_protected = true;
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Running,
            "protected launch wrappers keep ownership"
        );
        metadata.pane_dead = true;
        inst.update_status_with_metadata_inner(Some(&metadata), Some(&session_name));
        assert_eq!(
            inst.status,
            Status::Error,
            "death outranks a protected wrapper and title"
        );
        let evidence = inst.last_error_evidence.expect("dead-pane observation");
        assert_eq!(
            evidence.runtime,
            RuntimeEvidence::PaneExited { exit_code: None }
        );
        assert_eq!(evidence.origin, None, "exit is not a crash diagnosis");
        assert_eq!(evidence.retryable, None);
    }
}
