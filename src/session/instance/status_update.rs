//! Status polling: pane capture, hook reconciliation, and the transition
//! bookkeeping that decides what a row displays.

use super::*;

/// The rule [`Instance::detect_pane_now`] reports when the pane could not be captured.
pub const CAPTURE_FAILED_RULE: &str = "capture_failed";

/// The rule `Instance::detect_pane_for_input` reports when an owned Session's visible rows
/// cannot be read, so its dialog check could not run.
pub const PANE_UNREADABLE_RULE: &str = "pane_unreadable";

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
    #[cfg(any(test, debug_assertions))]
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

/// Core's input checks for an owned Session over the visible rows of the frame `plan` read: a
/// dialog it reads as waiting refuses input whatever the declared `status`, and its prompt box
/// counts, as `observation` reads it, when the declared read is idle. `height` is the pane height the caller read once, so
/// every check of one read agrees on the rows.
fn owned_input_status(
    plan: &tmux::DetectionPlan,
    status: Option<(Option<Status>, &'static str)>,
    fresh: Option<&str>,
    capture: (&str, usize),
    height: Option<usize>,
    observation: &tmux::Observation<'_>,
) -> Option<(Option<Status>, &'static str)> {
    let (frame, lines) = match fresh {
        Some(fresh) => (fresh, plan.capture_policy().scope.lines()),
        None => capture,
    };
    let visible = if lines == 0 {
        Some(frame)
    } else {
        height.map(|height| visible_rows(frame, height))
    };
    let Some(rows) = visible else {
        // No visible rows to hand core: an owned Session's dialog check cannot run.
        return if plan.is_owned() {
            Some((None, PANE_UNREADABLE_RULE))
        } else {
            status
        };
    };
    let idle = matches!(status, Some((Some(Status::Idle), _)));
    plan.owned_input_read(&tmux::utils::strip_ansi(rows), idle, observation)
        .map_or(status, |(read, rule)| Some((Some(read), rule)))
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
    try_capture_for_status(session, metadata, lines)
        .map(|(_, text)| text)
        .unwrap_or_default()
}

/// [`capture_for_status`], with a failed capture told apart from a blank pane.
fn try_capture_for_status(
    session: &tmux::Session,
    metadata: Option<&tmux::PaneMetadata>,
    lines: usize,
) -> Option<(String, String)> {
    let capture = |pane: String| {
        session
            .capture_pane_at(&pane, lines)
            .map(|text| (pane, text))
    };
    session
        .live_channel_pane(&tmux::TmuxCommandDeadline::new())
        .or_else(|| {
            metadata
                .filter(|m| m.first_window && !m.pane_id.is_empty())
                .map(|m| m.pane_id.clone())
        })
        .and_then(capture)
        .or_else(|| tmux::first_pane_id(session.name()).and_then(capture))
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

impl Instance {
    // Local polling measures from finalization; the Daemon uses persisted pane birth.
    pub const STARTUP_GRACE_SECS: u64 = 3;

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

    /// Drop a gone-pane error (`reports_tmux_session_gone`) left on a row that no longer has a
    /// tmux pane to speak for it, so the UI stops showing a message that cannot apply to it any more
    /// (a session converted to, or restarted in, the structured view).
    pub fn clear_stale_tmux_error(&mut self) {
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
    pub fn handoff_refused(session_id: &str) -> String {
        format!(
            "{HANDOFF_ENDED}: {}",
            Self::command_selector_remedy(session_id)
        )
    }

    /// The `last_error` of a Terminal handoff that recovery dropped because it can no longer
    /// finish, with the reason.
    pub fn handoff_dropped(reason: &str) -> String {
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

    /// Sets `agent_mode` from what a poll or tick saw, by `settle_agent_mode`.
    pub fn settle_mode(&mut self, prior: Option<String>, evidence: ModeEvidence) {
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

        if tmux::detector_applies(&self.source_profile, hook_tool) {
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
            let stale_running = hook.running_expired()
                && (tmux::has_pane_detector(&self.source_profile, &pane_tool)
                    || self.pane_is_stale_shell(metadata, &session));
            if !stale_running {
                return self.apply_hook_status(hook.status, &session, metadata);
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
            tmux::detect_status_from_content_for(
                self,
                &self.source_profile,
                &pane_content,
                &pane_tool,
            )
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

    pub(crate) const HOOK_RULE: &str = "hook";

    fn apply_hook_status(
        &mut self,
        status: Status,
        session: &tmux::Session,
        metadata: Option<&tmux::PaneMetadata>,
    ) -> ModeEvidence {
        self.status = status;
        self.detection = DetectionState {
            rule: Some(Self::HOOK_RULE),
            ..Default::default()
        };
        if status == Status::Error {
            self.explain_error_from_pane(session, metadata, false);
            self.record_terminal_error(
                ErrorEvidenceSource::TerminalText,
                Self::observed_pane_runtime(metadata, false),
            );
        } else {
            self.last_error.clear();
            self.last_error_evidence = None;
        }
        ModeEvidence::Unread
    }

    fn declared_wait_on_shell(
        &self,
        plan: &tmux::DetectionPlan,
        pane: Option<&str>,
        clean: &str,
        dead: bool,
    ) -> Option<(Status, &'static str)> {
        if self.expects_shell() {
            return None;
        }
        let visible = tmux::utils::shell_pane_screen(
            pane?,
            self.has_command_override(),
            pane_status::pane_looks_like_bare_shell_prompt(clean),
        )?;
        if !clean.ends_with(&visible) {
            return None;
        }
        let read = plan.detect(&visible, &tmux::Observation::new("", None));
        let status = read.status?;
        if status == Status::Waiting {
            return None;
        }
        if !dead && read.rule != tmux::detect::Detection::idle_by_default().rule {
            return Some((status, read.rule));
        }
        let status = resolve_detected_status(Status::Waiting, dead, true, false, clean, &self.tool);
        Some((status, "stale_shell"))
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
    /// that cannot be captured within `deadline` is `Unreadable` when a rule exists.
    /// An agent with no `[input_line]` table is `Unknown`.
    pub fn input_line_in(
        &self,
        session: &tmux::Session,
        pane: &str,
        deadline: &tmux::TmuxCommandDeadline,
    ) -> tmux::InputLine {
        let tool = self.input_line_tool();
        if !tmux::detect::has_input_line(&tool) {
            return tmux::InputLine::Unknown;
        }
        let Ok(capture) = session.try_capture_pane_in_with(pane, 0, deadline) else {
            return tmux::InputLine::Unreadable;
        };
        #[cfg(any(test, debug_assertions))]
        tmux::test_helpers::after_input_captured(pane);
        tmux::detect::input_line(&tool, &capture)
    }

    /// What the input box in `capture`, a coloured capture of the agent's pane, holds.
    pub fn input_line_of(&self, capture: &str) -> tmux::InputLine {
        tmux::detect::input_line(&self.input_line_tool(), capture)
    }

    /// Whether this agent declares an input-line rule.
    pub fn has_input_line_rule(&self) -> bool {
        tmux::detect::has_input_line(&self.input_line_tool())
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

    /// Polls [`Self::input_line_in`] until the box reads empty; once a draft or an unreadable
    /// rule-backed capture is seen, only an empty read within the budget passes. `blocked` decides on the plain
    /// screen each read came from, and a match ends the wait as [`tmux::InputLineWait::Blocked`]
    /// before the box's own state. `None` is a caller with nothing to match, and then no screen
    /// is read for it.
    pub fn wait_for_input_line_unless<B>(
        &self,
        session: &tmux::Session,
        pane: &str,
        budget: std::time::Duration,
        mut blocked: Option<impl FnMut(&str) -> Option<B>>,
    ) -> tmux::InputLineWait<B> {
        let deadline = std::time::Instant::now() + budget;
        #[cfg(any(test, debug_assertions))]
        tmux::test_helpers::record_input_wait_deadline(pane, deadline);
        let mut drafted = false;
        let mut unreadable = false;
        let refusal = |drafted: bool, unreadable: bool| {
            if unreadable && !drafted {
                tmux::InputLineWait::InputUnreadable
            } else {
                tmux::InputLineWait::Busy
            }
        };
        // The first read always gets a full command timeout, so a zero budget still reads once.
        let mut read = tmux::TmuxCommandDeadline::new();
        loop {
            let tool = self.input_line_tool();
            let has_rule = tmux::detect::has_input_line(&tool);
            // An agent with no input-line rule needs no capture of its own, but a caller's
            // blockers do, so only such a caller pays for one.
            let capture = (has_rule || blocked.is_some()).then(|| {
                #[cfg(any(test, debug_assertions))]
                if tmux::test_helpers::input_capture_fails(pane) {
                    anyhow::bail!("input capture failed in test");
                }
                session.try_capture_pane_in_with(pane, 0, &read)
            });
            let (line, screen) = match capture {
                Some(Ok(capture)) => {
                    #[cfg(any(test, debug_assertions))]
                    tmux::test_helpers::after_input_captured(pane);
                    let line = if has_rule {
                        tmux::detect::input_line(&tool, &capture)
                    } else {
                        tmux::InputLine::Unknown
                    };
                    (line, Some(capture))
                }
                // A rule-backed capture failure must be followed by a readable empty
                // box within the budget. A caller's dialog checks still run on every
                // readable capture before that box can clear.
                Some(Err(_)) if has_rule => (tmux::InputLine::Unreadable, None),
                // With no input-line rule, a caller looking for a dialog still refuses
                // an unreadable pane as before.
                Some(Err(_))
                    if blocked.is_some() && (!drafted || std::time::Instant::now() < deadline) =>
                {
                    return tmux::InputLineWait::Unreadable;
                }
                Some(Err(_)) => (tmux::InputLine::Unknown, None),
                None => (tmux::InputLine::Unknown, None),
            };
            if let Some(blocked) = blocked.as_mut() {
                if let Some(screen) = screen {
                    if let Some(blocker) = blocked(&tmux::utils::strip_ansi(&screen)) {
                        return tmux::InputLineWait::Blocked(blocker);
                    }
                }
            }
            match line {
                tmux::InputLine::Empty => {
                    return if (!drafted && !unreadable) || std::time::Instant::now() < deadline {
                        tmux::InputLineWait::Cleared
                    } else {
                        refusal(drafted, unreadable)
                    };
                }
                tmux::InputLine::Unknown if !drafted && !unreadable => {
                    return tmux::InputLineWait::Cleared;
                }
                tmux::InputLine::Unknown => {}
                tmux::InputLine::Unreadable => unreadable = true,
                tmux::InputLine::Draft => {
                    #[cfg(any(test, debug_assertions))]
                    if !drafted {
                        tmux::test_helpers::observe_draft(pane);
                    }
                    drafted = true;
                }
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return refusal(drafted, unreadable);
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(200)));
            if std::time::Instant::now() >= deadline {
                return refusal(drafted, unreadable);
            }
            read = tmux::TmuxCommandDeadline::until(deadline);
        }
    }

    /// Whether a worktree edit can proceed without moving a terminal agent's active checkout.
    /// Reads fresh tmux inventory and pane evidence without changing this Instance's displayed
    /// status. Only a confirmed absent/dead pane or a positively detected Idle is safe; a kept
    /// viewer status, unmatched rules, capture failure, or unreachable tmux is not evidence of idle.
    pub fn terminal_worktree_edit_is_safe(&self) -> bool {
        if self.is_structured()
            || self.status == Status::Starting
            || !self.launch_is_finalized()
            || self.has_fresh_lifecycle_reservation(Timestamp::now())
        {
            return false;
        }

        // This lookup refreshes the inventory even when the shared cache is still fresh, and
        // refuses ambiguous identities rather than mistaking a title-derived miss for absence.
        let derived = tmux::Session::generate_name(&self.id, &self.title);
        let session = match tmux::unique_or_derived_agent_session_name(&self.id, &derived) {
            Ok(Some(name)) => tmux::Session::from_name(&name),
            Ok(None) => return true,
            Err(_) => return false,
        };
        let deadline = tmux::TmuxCommandDeadline::new();
        let Some(pinned) = session.worktree_edit_pane(&deadline) else {
            return false;
        };
        let (pane, _, _, dead) = &pinned;
        if *dead {
            return true;
        }

        let profile = &self.source_profile;
        let rules_tool = tmux::status_rules::detection_tool(profile, &self.tool, &self.detect_as);
        let alias = tmux::status_rules::effective_detect_as(profile, &self.tool, &self.detect_as);
        let manifest_tool: &str = if alias.is_empty() { &self.tool } else { &alias };
        let lines = tmux::DetectionPlan::for_instance(self, profile, &rules_tool, manifest_tool)
            .map_or(0, |plan| plan.capture_policy().scope.lines());
        let Ok(capture) = session.try_capture_pane_in_with(pane, lines, &deadline) else {
            return false;
        };
        let hook = HookRead::load(&self.id).map(HookRead::observation);
        let clean = tmux::utils::strip_ansi(&capture);
        // A core manifest can recognize a viewer even when configured or declared rules
        // report Idle for display. A viewer hides the state this guard needs to establish.
        if tmux::detect::has_manifest(manifest_tool) {
            let title = tmux::utils::pane_title_at(pane).unwrap_or_default();
            let observation = tmux::Observation::new(&title, hook);
            if tmux::detect::detect(manifest_tool, &clean, &observation)
                .is_some_and(|detection| detection.status.is_none())
            {
                return false;
            }
        }
        let hook_idle = hook.is_some_and(|hook| hook.status == Status::Idle);
        let configured = tmux::status_rules::has_rules(profile, &rules_tool);
        // Configured rules outrank the hook for display and default to Idle, so here a busy
        // hook or an unmatched screen still refuses.
        if configured
            && (hook.is_some_and(|hook| hook.status != Status::Idle && !hook.running_expired())
                || tmux::status_rules::matched_rule(profile, &rules_tool, &clean)
                    != Some(Status::Idle))
        {
            return false;
        }
        let idle =
            match self.detect_pane_now(profile, &session, Some((&capture, lines)), Some(pane)) {
                // A no-match default is evidence only beside an idle hook.
                Some((Some(Status::Idle), rule)) => {
                    hook_idle || rule != tmux::detect::Detection::idle_by_default().rule
                }
                // No manifest reads this pane.
                None => configured || hook_idle,
                _ => false,
            };
        idle && session.worktree_edit_pane(&deadline).as_ref() == Some(&pinned)
    }

    /// A status read of this session's pane taken now, through its detection manifest, for
    /// callers outside the poller (`aoe session show`, MCP). `None` when the agent has no
    /// manifest. `reuse` is a capture the caller already took and how many lines it holds; it is
    /// used when it covers the manifest's scope. A fresh capture reads `pane` when given, else the
    /// session's live pane. Returns the detected status (`None` for an
    /// agent-owned viewer, or for a failed capture with nothing to reuse) and the rule that
    /// decided it.
    pub fn detect_pane_now(
        &self,
        profile: &str,
        session: &tmux::Session,
        reuse: Option<(&str, usize)>,
        pane: Option<&str>,
    ) -> Option<(Option<Status>, &'static str)> {
        self.detect_pane_frame(profile, session, reuse, pane, false)
    }

    /// [`Self::detect_pane_now`]; with `for_input`, a check before typing into `pane`, which
    /// needs `reuse` and `pane` and reads core's input checks with the plan that read the frame.
    fn detect_pane_frame(
        &self,
        profile: &str,
        session: &tmux::Session,
        reuse: Option<(&str, usize)>,
        pane: Option<&str>,
        for_input: bool,
    ) -> Option<(Option<Status>, &'static str)> {
        let dead = match pane {
            Some(pane) => tmux::utils::is_pane_dead_at(pane),
            None => session.is_pane_dead(),
        };
        if let Some(owned) = self.owned_frame_status(dead) {
            return Some(owned);
        }
        let alias = tmux::status_rules::effective_detect_as(profile, &self.tool, &self.detect_as);
        let manifest_tool: &str = if alias.is_empty() { &self.tool } else { &alias };
        let rules_tool = tmux::status_rules::detection_tool(profile, &self.tool, &self.detect_as);
        let plan = tmux::DetectionPlan::for_instance(self, profile, &rules_tool, manifest_tool)?;
        let frame_lines = match reuse {
            Some((_, lines)) if plan.capture_policy().scope.can_reuse(lines) => lines,
            _ => plan.capture_policy().scope.lines(),
        };
        let height = pane
            .filter(|_| for_input && frame_lines != 0)
            .and_then(tmux::utils::pane_height_at);
        self.detect_pane_with_plan(
            &plan,
            session,
            reuse,
            pane,
            for_input.then_some(height),
            dead,
        )
    }

    /// The status an agent integration that owns this Session reports, with its rule.
    fn owned_frame_status(&self, dead: bool) -> Option<(Option<Status>, &'static str)> {
        let (status, reported) = crate::plugin::agent_integration::owned_status(self, dead)?;
        let rule = if reported {
            crate::plugin::agent_integration::OWNED_RULE
        } else {
            crate::plugin::agent_integration::OWNED_UNAVAILABLE_RULE
        };
        Some((Some(status), rule))
    }

    /// The read of [`Self::detect_pane_frame`] after its plan lookup, with the caller's `plan`.
    /// `input_height` is the pane height read once, present only for a check before typing.
    fn detect_pane_with_plan(
        &self,
        plan: &tmux::DetectionPlan<'_>,
        session: &tmux::Session,
        reuse: Option<(&str, usize)>,
        pane: Option<&str>,
        input_height: Option<Option<usize>>,
        dead: bool,
    ) -> Option<(Option<Status>, &'static str)> {
        let hook = HookRead::load(&self.id).map(HookRead::observation);
        let for_input = input_height.is_some();
        if !for_input {
            if let Some(status) = plan.hook_before_pane(hook) {
                if dead {
                    return Some((Some(Status::Error), "dead_pane"));
                }
                return Some((Some(status), Self::HOOK_RULE));
            }
        }
        let policy = plan.capture_policy();
        let fresh = match reuse {
            Some((_, lines)) if policy.scope.can_reuse(lines) => None,
            _ => match pane {
                Some(pane) => session
                    .try_capture_pane_in(pane, policy.scope.lines())
                    .ok()
                    .map(|text| (pane.to_owned(), text)),
                None => session
                    .capture_pane_with_id(policy.scope.lines())
                    .ok()
                    .flatten(),
            },
        };
        let pane = fresh.as_ref().map(|(id, _)| id.as_str()).or(pane);
        let fresh = fresh.as_ref().map(|(_, text)| text.as_str());
        let Some(content) = detection_content(fresh, reuse) else {
            return Some((None, CAPTURE_FAILED_RULE));
        };
        let title = match pane {
            Some(pane) => tmux::utils::pane_title_at(pane),
            None => tmux::utils::pane_title(session.name()),
        }
        .unwrap_or_default();
        let observation = tmux::Observation::new(&title, hook);
        let clean = tmux::utils::strip_ansi(content);
        let detection = plan.detect(&clean, &observation);
        if !for_input && plan.declared_wait(detection.status) {
            if let Some((status, rule)) = self.declared_wait_on_shell(plan, pane, &clean, dead) {
                return Some((Some(status), rule));
            }
        }
        let status = Some((detection.status, detection.rule));
        match (input_height, reuse, pane) {
            (Some(height), Some(capture), Some(_)) => {
                owned_input_status(plan, status, fresh, capture, height, &observation)
            }
            _ => status,
        }
    }

    /// [`Self::detect_pane_now`] for a check before typing into `pane`. For an owned Session,
    /// core's manifest wins where the declared rules miss: a dialog it reads as waiting refuses
    /// input whatever the declared status, and its prompt box counts when the declared read is
    /// idle. Core reads the visible rows of the frame that decided the declared status. The
    /// displayed status stays on the plain read.
    pub fn detect_pane_for_input(
        &self,
        profile: &str,
        session: &tmux::Session,
        capture: (&str, usize),
        pane: &str,
    ) -> Option<(Option<Status>, &'static str)> {
        self.detect_pane_frame(profile, session, Some(capture), Some(pane), true)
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
        let plan = tmux::DetectionPlan::for_instance(self, profile, &rules_tool, manifest_tool)?;
        if !plan.screen_can_read_idle() {
            return None;
        }
        let Some(content) = session.capture_pane_at(pane_id, plan.capture_policy().scope.lines())
        else {
            return Some(false);
        };
        let clean = tmux::utils::strip_ansi(&content);
        let detection = plan.detect(&clean, &tmux::Observation::new("", None));
        Some(
            detection.status == Some(Status::Idle)
                && detection.rule != tmux::detect::Detection::idle_by_default().rule,
        )
    }

    /// [`Self::detect_pane_now`] of `pane` and what its input box holds, both from one capture,
    /// so a frame change can't pair one screen's status with another's box, plus that capture's
    /// text so a caller can match it for anything else. A failed capture is retried once, and all
    /// three are read from the one that succeeds. An ambiguous retry does not erase the first
    /// failure for an input-line rule. The box is read from the capture's visible
    /// rows, as [`Self::input_line_in`] reads it: one left in the scrollback is no box.
    pub fn detect_pane_and_input_line_now(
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
        let plan = tmux::DetectionPlan::for_instance(self, profile, &rules_tool, manifest_tool);
        let lines = plan
            .as_ref()
            .map_or(0, |plan| plan.capture_policy().scope.lines());
        let first = readiness_capture(session, pane, lines);
        let retried = first.is_none();
        let Some(capture) = first.or_else(|| readiness_capture(session, pane, lines)) else {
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
            let input = if tmux::detect::has_input_line(&self.input_line_tool()) {
                tmux::InputLine::Unreadable
            } else {
                tmux::InputLine::Unknown
            };
            return (status, input, None);
        };
        #[cfg(any(test, debug_assertions))]
        tmux::test_helpers::after_screen_captured(pane);
        let height = if lines == 0 {
            None
        } else {
            tmux::utils::pane_height_at(pane)
        };
        let visible = if lines == 0 {
            Some(capture.as_str())
        } else {
            height.map(|height| visible_rows(&capture, height))
        };
        let input = if !tmux::detect::has_input_line(&self.input_line_tool()) {
            tmux::InputLine::Unknown
        } else {
            let input =
                visible.map_or(tmux::InputLine::Unreadable, |rows| self.input_line_of(rows));
            // A retry can prove a draft or an empty box, but ambiguity cannot undo a failed read.
            if retried && input == tmux::InputLine::Unknown {
                tmux::InputLine::Unreadable
            } else {
                input
            }
        };
        let dead = tmux::utils::is_pane_dead_at(pane);
        let status = self.owned_frame_status(dead).or_else(|| {
            let plan = plan.as_ref()?;
            self.detect_pane_with_plan(
                plan,
                session,
                Some((&capture, lines)),
                Some(pane),
                Some(height),
                dead,
            )
        });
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
        let Some(plan) =
            tmux::DetectionPlan::for_instance(self, &self.source_profile, rules_tool, agent)
        else {
            // A plugin reload withdrew the declaration between selection and this read, so
            // nothing describes the screen now: keep the last verdict and let the next poll
            // select again.
            return ModeEvidence::Kept { pane: None };
        };
        let observed_hook = hook.map(HookRead::observation);
        if let Some(status) = plan.hook_before_pane(observed_hook) {
            return self.apply_hook_status(status, session, metadata);
        }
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
        let observation = tmux::Observation::new(osc_title, observed_hook);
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

        let recheck_wait = plan.declared_wait(Some(self.status))
            && metadata
                .and_then(|meta| meta.pane_current_command.as_deref())
                .is_none_or(tmux::utils::is_shell_command);
        if screen_unchanged && self.detection.pane_dead == is_dead && !recheck_wait {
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
        let (pane_id, pane_content) = captured.unwrap_or_default();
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

        let has_command_override = self.has_command_override();
        let stale_shell = || {
            !has_command_override
                && !is_dead
                && if policy.observe_ownership {
                    !live_owned
                } else {
                    self.pane_is_stale_shell(metadata, session)
                }
        };
        // A viewer can outlive its agent in the capture; a dead pane or a stale shell
        // still needs the ordinary exited-agent resolution.
        let kept_on_shell = capture_ok && detection.status.is_none() && stale_shell();
        let Some(candidate) = detection
            .status
            .or((is_dead || kept_on_shell).then_some(Status::Idle))
        else {
            // A live agent-owned viewer keeps its last status.
            self.stamp_capture(capture_ok, activity, captured_at, is_dead);
            self.detection.rule = Some(detection.rule);
            self.detection.observation_key = observation_key;
            if capture_ok {
                self.detection.rules_generation = rules_generation;
            }
            self.detection.hook = hook_stamp;
            return mode_evidence;
        };

        let declared_wait = !is_dead && plan.declared_wait(detection.status);
        let (candidate, rule, shell_stale) = if declared_wait {
            let pane = capture_ok.then_some(pane_id.as_str());
            match self.declared_wait_on_shell(&plan, pane, &clean, is_dead) {
                Some((status, rule)) => (status, rule, true),
                None => (candidate, detection.rule, false),
            }
        } else {
            let shell_stale = kept_on_shell
                || ((candidate == Status::Idle
                    || (candidate == Status::Waiting && !detection.visible))
                    && stale_shell());
            let status = resolve_detected_status(
                candidate,
                is_dead,
                shell_stale,
                has_command_override,
                &pane_content,
                &self.tool,
            );
            (status, detection.rule, shell_stale)
        };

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
        let activity = if declared_wait {
            activity
                .filter(|_| !shell_stale && metadata.is_some_and(|meta| meta.pane_id == pane_id))
        } else {
            activity
        };
        self.stamp_capture(capture_ok, activity, captured_at, is_dead);
        self.detection.rule = Some(rule);
        self.detection.observation_key = observation_key;
        if capture_ok {
            self.detection.rules_generation = rules_generation;
        }
        self.detection.hook = hook_stamp;
        tracing::trace!(target: "session.store",
            "status '{}': manifest rule={} candidate={:?} visible={} -> {:?}",
            self.title, rule, candidate, detection.visible, self.status);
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
pub enum ModeEvidence {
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
pub struct ModePane {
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
    #[serial_test::serial]
    fn terminal_worktree_safety_reads_live_screen_without_changing_displayed_status() {
        tmux::test_helpers::require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        let rule = "─".repeat(60);
        let idle = format!("{rule}\n❯ \n{rule}\n");
        let viewer = "showing detailed transcript · ctrl+o to toggle\n";
        let picker = "Select model\nEnter to set as default\nEsc to cancel\n";
        for (tool, screen, hook, displayed, expected) in [
            ("claude", idle.as_str(), None, Status::Running, true),
            (
                "claude",
                idle.as_str(),
                Some("running"),
                Status::Idle,
                false,
            ),
            (
                "claude",
                "quiet screen\n",
                Some("idle"),
                Status::Running,
                true,
            ),
            (
                "claude",
                "quiet screen\n",
                Some("waiting"),
                Status::Idle,
                false,
            ),
            (
                "claude",
                "quiet screen\n",
                Some("error"),
                Status::Idle,
                false,
            ),
            ("claude", "quiet screen\n", None, Status::Idle, false),
            ("claude", viewer, Some("idle"), Status::Idle, false),
            ("claude", picker, Some("idle"), Status::Idle, false),
            // No idle screen rule, then no manifest at all: the hook is the evidence.
            (
                "gemini",
                "quiet screen\n",
                Some("idle"),
                Status::Running,
                true,
            ),
            ("gemini", "quiet screen\n", None, Status::Idle, false),
            (
                "kiro",
                "quiet screen\n",
                Some("idle"),
                Status::Running,
                true,
            ),
            (
                "kiro",
                "quiet screen\n",
                Some("running"),
                Status::Idle,
                false,
            ),
        ] {
            let mut inst = Instance::new("worktree safety screen", "/tmp");
            inst.tool = tool.into();
            inst.runtime = crate::session::View::Terminal;
            inst.status = displayed;
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let frame = home.path().join("screen.txt");
            std::fs::write(&frame, format!("{screen}\nsafety-ready\n")).unwrap();
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&frame)));
            assert!(wait_for_pane(&name, "safety-ready"));
            if let Some(hook) = hook {
                write_hook_status(&inst.id, hook);
            }
            let before = serde_json::to_value(&inst).unwrap();
            assert_eq!(
                inst.terminal_worktree_edit_is_safe(),
                expected,
                "{tool} {screen:?} {hook:?}"
            );
            assert_eq!(serde_json::to_value(&inst).unwrap(), before);
        }
    }

    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_requires_positive_configured_idle_with_or_without_manifest() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        const PROFILE: &str = "terminal-worktree-safety-rules";
        for tool in ["claude", "custom-safety-agent"] {
            for (matched, expected) in [(true, true), (false, false)] {
                let _rules = install_status_rules(
                    PROFILE,
                    tool,
                    vec![crate::session::config::StatusRule {
                        status: crate::agents::HookStatus::Idle,
                        contains: Some(
                            if matched {
                                "safety-ready"
                            } else {
                                "not-on-screen"
                            }
                            .into(),
                        ),
                        regex: None,
                    }],
                );
                let mut inst = Instance::new("worktree safety rules", "/tmp");
                inst.tool = tool.into();
                inst.source_profile = PROFILE.into();
                inst.runtime = crate::session::View::Terminal;
                inst.status = Status::Stopped;
                let name = tmux::Session::generate_name(&inst.id, &inst.title);
                let _pane = spawn_pane(&name, "echo safety-ready; sleep 300");
                assert!(wait_for_pane(&name, "safety-ready"));
                assert_eq!(
                    inst.terminal_worktree_edit_is_safe(),
                    expected,
                    "{tool} matched={matched}"
                );
                write_hook_status(&inst.id, "running");
                assert!(!inst.terminal_worktree_edit_is_safe(), "{tool} busy hook");
                assert_eq!(inst.status, Status::Stopped);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_vetoes_viewer_and_picker_despite_configured_idle() {
        tmux::test_helpers::require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        const PROFILE: &str = "terminal-worktree-viewer-veto";
        let _rules = install_status_rules(
            PROFILE,
            "claude",
            vec![crate::session::config::StatusRule {
                status: crate::agents::HookStatus::Idle,
                contains: Some("safety-ready".into()),
                regex: None,
            }],
        );
        for (screen, expected) in [
            ("quiet screen\n", true),
            ("showing detailed transcript · ctrl+o to toggle\n", false),
            (
                "Select model\nEnter to set as default\nEsc to cancel\n",
                false,
            ),
        ] {
            let inst = Instance {
                tool: "claude".into(),
                source_profile: PROFILE.into(),
                runtime: crate::session::View::Terminal,
                status: Status::Stopped,
                ..Instance::new("worktree viewer veto", "/tmp")
            };
            let name = tmux::Session::generate_name(&inst.id, &inst.title);
            let frame = home.path().join("viewer-veto.txt");
            std::fs::write(&frame, format!("{screen}safety-ready\n")).unwrap();
            let _pane = spawn_pane(&name, &format!("cat {}; sleep 300", shell_quote(&frame)));
            assert!(wait_for_pane(&name, "safety-ready"));
            let session = tmux::Session::from_name(&name);
            assert_eq!(
                inst.detect_pane_now(PROFILE, &session, None, None),
                Some((Some(Status::Idle), "configured_status_rule")),
                "{screen:?}"
            );
            assert_eq!(
                inst.terminal_worktree_edit_is_safe(),
                expected,
                "{screen:?}"
            );
        }
    }
    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_refreshes_presence_and_preserves_lifecycle_fences() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let cache = tmux::SessionCacheGuard::capture_restore_only();
        let mut inst = Instance::new("worktree safety absence", "/tmp");
        inst.runtime = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        // A stale positive cannot stop an absent session from being edited.
        cache.force_present(&[&name]);
        for status in [Status::Stopped, Status::Error, Status::Running] {
            inst.status = status;
            assert!(inst.terminal_worktree_edit_is_safe(), "absent {status:?}");
        }
        for status in [Status::Starting, Status::Creating, Status::Deleting] {
            inst.status = status;
            assert!(!inst.terminal_worktree_edit_is_safe(), "absent {status:?}");
        }
        inst.status = Status::Idle;
        let generation = inst
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        assert!(!inst.terminal_worktree_edit_is_safe());
        assert!(inst.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation));

        let _pane = spawn_pane(&name, "sleep 300");
        let pane = tmux::first_pane_id(&name).unwrap();
        assert!(tmux::tmux_command()
            .args(["set-option", "-p", "-t", &pane, "remain-on-exit", "on"])
            .status()
            .unwrap()
            .success());
        assert!(tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exit 0"])
            .status()
            .unwrap()
            .success());
        tmux::test_helpers::wait_for_pane_dead(&pane);
        cache.force_present(&[]);
        inst.status = Status::Running;
        assert!(
            inst.terminal_worktree_edit_is_safe(),
            "a fresh scan finds the corpse"
        );
        let other = tmux::Session::generate_name(&inst.id, "another worktree safety name");
        let _other = spawn_pane(&other, "sleep 300");
        assert!(
            !inst.terminal_worktree_edit_is_safe(),
            "ambiguous agent identity"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_uses_the_bound_agent_after_a_pane_swap() {
        tmux::test_helpers::require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        let mut inst = Instance::new("worktree safety bound pane", "/tmp");
        inst.tool = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = spawn_pane(&name, "echo safety-ready; exec cat");
        assert!(wait_for_pane(&name, "safety-ready"));
        let agent = tmux::first_pane_id(&name).unwrap();
        let channel = tmux::vt::register_live_for_test(&name, home.path(), false);
        let sibling = tmux::test_helpers::split_pane(&name, "exec cat");
        let run = |args: &[&str]| {
            let output = tmux::tmux_command().args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        run(&["swap-pane", "-s", &sibling, "-t", &agent]);
        run(&["set-option", "-p", "-t", &sibling, "remain-on-exit", "on"]);
        run(&["respawn-pane", "-k", "-t", &sibling, "exit 0"]);
        tmux::test_helpers::wait_for_pane_dead(&sibling);
        assert_eq!(
            tmux::first_pane_id(&name).as_deref(),
            Some(sibling.as_str())
        );

        write_hook_status(&inst.id, "running");
        assert!(!inst.terminal_worktree_edit_is_safe(), "live agent is busy");
        write_hook_status(&inst.id, "idle");
        assert!(inst.terminal_worktree_edit_is_safe(), "live agent is idle");
        drop(channel);
        assert!(!inst.terminal_worktree_edit_is_safe(), "unbound split");
    }

    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_reads_a_legacy_agent_named_like_a_paired_terminal() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        let mut inst = Instance::new("term legacy", "/tmp");
        inst.tool = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        // No `@aoe_kind` marker, as for a session created before it existed.
        let _pane = spawn_pane(&name, "echo safety-ready; sleep 300");
        assert!(wait_for_pane(&name, "safety-ready"));
        write_hook_status(&inst.id, "running");
        assert!(!inst.terminal_worktree_edit_is_safe(), "busy legacy agent");
        // Idle once exited, so a pick of this pane alone would read as safe.
        let other = tmux::Session::generate_name(&inst.id, "another name");
        let other_pane = spawn_pane(&other, "sleep 300");
        let pane = tmux::first_pane_id(&other).unwrap();
        assert!(tmux::tmux_command()
            .args(["set-option", "-p", "-t", &pane, "remain-on-exit", "on"])
            .status()
            .unwrap()
            .success());
        assert!(tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exit 0"])
            .status()
            .unwrap()
            .success());
        tmux::test_helpers::wait_for_pane_dead(&pane);
        assert!(
            !inst.terminal_worktree_edit_is_safe(),
            "two names for one agent"
        );
        drop(other_pane);
        assert!(tmux::tmux_command()
            .args(["set-option", "-t", &name, "@aoe_kind", "term"])
            .status()
            .unwrap()
            .success());
        assert!(
            inst.terminal_worktree_edit_is_safe(),
            "marked as a terminal"
        );
    }

    #[test]
    #[serial_test::serial]
    fn terminal_worktree_safety_rejects_failed_capture_and_unknown_inventory() {
        use std::os::unix::fs::PermissionsExt;
        tmux::test_helpers::require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let _cache = tmux::SessionCacheGuard::capture_restore_only();
        let real_tmux = which::which("tmux").expect("tmux executable");
        let mut inst = Instance::new("worktree safety failures", "/tmp");
        inst.tool = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        inst.status = Status::Idle;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = spawn_pane(&name, "echo safety-ready; sleep 300");
        assert!(wait_for_pane(&name, "safety-ready"));
        write_hook_status(&inst.id, "idle");
        assert!(inst.terminal_worktree_edit_is_safe());
        let shim = home.path().join("tmux");
        for refused in ["capture-pane", "list-sessions", "list-panes"] {
            std::fs::write(&shim, format!(
                "#!/bin/sh\ncase \" $* \" in *\" {refused} \"*) echo 'permission denied' >&2; exit 1 ;; esac\nexec {} \"$@\"\n",
                shell_quote(&real_tmux),
            )).unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = crate::session::test_support::path_prepended(home.path());
            assert!(!inst.terminal_worktree_edit_is_safe(), "failed {refused}");
            assert_eq!(inst.status, Status::Idle);
            drop(path);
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
        inst.runtime = crate::session::View::Terminal;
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

    fn hooked_pane_plugin() -> (crate::plugin::TestRegistryGuard, Instance) {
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
status = "waiting"
contains = "proceed?"
[[agent_integrations.detection.pane]]
status = "running"
contains = "processing"
[[agent_integrations.detection.pane]]
status = "error"
contains = "task failed"
"#,
        )
        .unwrap();
        let registry =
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
        let mut inst = Instance::new("hooked pane", "/tmp");
        inst.tool = "hookedhelper".into();
        inst.runtime = crate::session::View::Terminal;
        (registry, inst)
    }

    #[test]
    #[serial_test::serial]
    fn a_declared_pane_fallback_keeps_the_plugins_hook_status() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let (_registry, mut inst) = hooked_pane_plugin();
        let cache = crate::tmux::SessionCacheGuard::capture();
        inst.command = inst.tool.clone();
        let session = inst.tmux_session().unwrap();
        let _pane = spawn_pane(
            session.name(),
            "echo 'proceed?'; read first; seq 45; PS1='shell$ ' bash --noprofile --norc -i; exec cat",
        );
        assert!(wait_for_pane(session.name(), "proceed?"));
        let pane = tmux::first_pane_id(session.name()).unwrap();
        let shell = tmux::test_helpers::wait_for_pane_shell(&pane);
        let metadata = live_pane_metadata(session.name(), &shell, Some(100));
        let check = |inst: &mut Instance, expected| {
            cache.force_present(&[session.name()]);
            inst.update_status_with_metadata_inner(Some(&metadata), None);
            let (now, _) = inst
                .detect_pane_now(&inst.source_profile, &session, None, None)
                .unwrap();
            assert_eq!((inst.status, now), (expected, Some(expected)));
        };
        write_hook_status(&inst.id, "idle");
        check(&mut inst, Status::Idle);
        write_hook_status(&inst.id, "running");
        check(&mut inst, Status::Running);
        let (input, _, _) =
            inst.detect_pane_and_input_line_now(&inst.source_profile, &session, &pane);
        assert_eq!(input.unwrap().0, Some(Status::Waiting));
        set_hook_status_mtime(
            &inst.id,
            std::time::SystemTime::now() - Duration::from_secs(1000),
        );
        check(&mut inst, Status::Waiting);
        let agent = live_pane_metadata(session.name(), &inst.tool, Some(100));
        cache.force_present(&[session.name()]);
        inst.update_status_with_metadata_inner(Some(&agent), None);
        assert_eq!(inst.detection.rule, Some("screen_unchanged"));
        session.send_raw_bytes(b"\r").unwrap();
        assert!(wait_for_pane(session.name(), "shell$"));
        assert!(session.capture_pane(50).unwrap().contains("proceed?"));
        check(&mut inst, Status::Error);
        session.send_raw_bytes(b"\x04").unwrap();
        tmux::test_helpers::wait_for_pane_command(&pane, "cat");
        assert!(session.capture_pane(50).unwrap().contains("proceed?"));
        cache.force_present(&[session.name()]);
        inst.update_status_with_metadata_inner(Some(&agent), None);
        assert_eq!(inst.status, Status::Waiting);
        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    #[test]
    #[serial_test::serial]
    fn declared_wait_uses_the_fallback_panes_shell() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let (_registry, mut inst) = hooked_pane_plugin();
        let session = inst.tmux_session().unwrap();
        let _pane = spawn_pane(
            session.name(),
            "echo 'proceed?'; seq 45; printf 'shell$ '; read last",
        );
        assert!(wait_for_pane(session.name(), "shell$"));
        let other = spawn_pane(&format!("{}_other", session.name()), "exec cat");
        let metadata = live_pane_metadata(other.name(), "cat", Some(100));
        tmux::refresh_session_cache();
        inst.update_status_with_metadata_inner(Some(&metadata), Some(session.name()));
        assert_eq!(inst.status, Status::Error);
    }

    #[test]
    #[serial_test::serial]
    fn a_protected_pane_keeps_the_wait_until_the_agent_returns_to_a_shell() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let (_registry, mut inst) = hooked_pane_plugin();
        let session = inst.tmux_session().unwrap();
        let _guard = tmux::test_helpers::TmuxTestSession::from_name(session.name());
        session
            .create_with_size(
                "/tmp",
                Some(
                    r#"bash -c 'echo "proceed?"; seq 45; printf "live$ "; read answer; export PS1="shell$ "; exec bash --noprofile --norc -i'; :"#,
                ),
                Some((120, 40)),
                "default",
            )
            .unwrap();
        assert!(tmux::utils::pane_start_command_is_protected(session.name()));
        tmux::refresh_session_cache();
        for (prompt, expected) in [("live$", Status::Waiting), ("shell$", Status::Error)] {
            assert!(wait_for_pane(session.name(), prompt));
            assert!(session.capture_pane(50).unwrap().contains("proceed?"));
            inst.update_status_with_metadata_inner(None, Some(session.name()));
            let (now, _) = inst
                .detect_pane_now("default", &session, None, None)
                .unwrap();
            assert_eq!((inst.status, now), (expected, Some(expected)), "{prompt}");
            if expected == Status::Waiting {
                session.send_raw_bytes(b"\r").unwrap();
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn shrinking_a_pane_after_capture_keeps_a_visible_question_waiting() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let (_registry, inst) = hooked_pane_plugin();
        let session = inst.tmux_session().unwrap();
        let _pane = spawn_pane(
            session.name(),
            "echo 'proceed?'; printf 'shell$ '; read reply",
        );
        assert!(wait_for_pane(session.name(), "shell$"));
        let (pane, frame) = session.capture_pane_with_id(50).unwrap().unwrap();
        assert!(tmux::tmux_command()
            .args(["resize-window", "-t", &pane, "-y", "10"])
            .status()
            .unwrap()
            .success());
        assert!(session
            .capture_pane_at(&pane, 0)
            .unwrap()
            .contains("proceed?"));
        let (status, _) = inst
            .detect_pane_now("default", &session, Some((&frame, 50)), Some(&pane))
            .unwrap();
        assert_eq!(status, Some(Status::Waiting));
    }

    #[test]
    #[serial_test::serial]
    fn visible_plugin_rules_replace_a_wait_in_shell_scrollback() {
        tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        for (message, expected) in [
            ("processing", Status::Running),
            ("task failed", Status::Error),
        ] {
            let (_registry, mut inst) = hooked_pane_plugin();
            let session = inst.tmux_session().unwrap();
            let _pane = spawn_pane(
                session.name(),
                &format!(
                    r"echo 'proceed?'; seq 45; printf '\033[32m{message} \033[0m\n'; read last"
                ),
            );
            assert!(wait_for_pane(session.name(), message));
            assert!(session.capture_pane(50).unwrap().contains("proceed?"));
            tmux::refresh_session_cache();
            inst.update_status_with_metadata_inner(None, Some(session.name()));
            let (now, _) = inst
                .detect_pane_now("default", &session, None, None)
                .unwrap();
            assert_eq!((inst.status, now), (expected, Some(expected)), "{message}");
        }
    }

    /// For the Session a takeover launched, a declared pane rule that matches decides; with no
    /// match the hook does, until a `running` one outlives its bound.
    #[test]
    #[serial_test::serial]
    fn an_owned_session_reads_declared_pane_rules_ahead_of_its_hook() {
        use crate::plugin::agent_integration::tests::takeover_plugin;
        use crate::tmux::{detect::HookObservation, status_detection::LEGACY_RUNNING_HOOK_MAX_AGE};
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let plugins = takeover_plugin("aoe.takeover", "claude", true, true);
        let _registry = crate::plugin::install_test_registry(plugins);
        let cache = crate::tmux::SessionCacheGuard::capture();
        let mut inst = Instance::new("aoe_test_owned_hook_wins", "/tmp");
        inst.tool = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        inst.status = Status::Running;
        inst.launch_declaration = Some(crate::session::LaunchDeclaration {
            plugin: "aoe.takeover".into(),
            command: "claude-next".into(),
        });
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        cache.force_present(&[name.as_str()]);
        write_hook_status(&inst.id, "waiting");

        // The poller runs the owned plan, not core's hook and screen reconciliation.
        inst.update_status_with_metadata_inner(None, Some(&name));
        assert_eq!(
            (inst.status, inst.detection.rule),
            (Status::Waiting, Some("owned_hook"))
        );

        // One-shot readers use the same plan: a matching declared rule, else the hook.
        let plan =
            tmux::DetectionPlan::for_instance(&inst, &inst.source_profile, "claude", "claude")
                .unwrap();
        let stale = LEGACY_RUNNING_HOOK_MAX_AGE + Duration::from_secs(1);
        let hook = |status, age| {
            Some(HookObservation {
                status,
                age: Some(age),
            })
        };
        for (screen, observed, expected) in [
            (
                "plugin-says-busy",
                hook(Status::Waiting, Duration::ZERO),
                Status::Running,
            ),
            ("quiet", hook(Status::Waiting, stale), Status::Waiting),
            (
                "quiet",
                hook(Status::Running, Duration::ZERO),
                Status::Running,
            ),
            ("quiet", hook(Status::Running, stale), Status::Idle),
            ("plugin-says-busy", None, Status::Running),
        ] {
            let read = plan.detect(screen, &tmux::Observation::new("", observed));
            assert_eq!(read.status, Some(expected), "{screen}");
        }

        // An input check also sees a dialog the declared rules miss, as core's manifest reads it.
        let dialog = "Do you want to proceed?\n  \u{276f} 1. Yes\n    2. No\n\n  Esc to cancel";
        assert_eq!(
            plan.detect(dialog, &tmux::Observation::new("", None))
                .status,
            Some(Status::Idle)
        );
        // A dialog refuses input whatever the declared status; a prompt box only when it reads idle.
        let busy_dialog = format!("plugin-says-busy\n{dialog}");
        // An idle title is core's positive read only under the captured observation.
        let idle_title = "\u{2733} Claude";
        for (screen, idle, title, expected) in [
            (dialog, true, "", Some(Status::Waiting)),
            (dialog, false, "", Some(Status::Waiting)),
            (dialog, true, idle_title, Some(Status::Waiting)),
            (busy_dialog.as_str(), false, "", Some(Status::Waiting)),
            ("quiet", true, "", None),
            ("quiet", true, idle_title, Some(Status::Idle)),
            ("quiet", false, idle_title, None),
        ] {
            let observation = tmux::Observation::new(title, None);
            assert_eq!(
                plan.owned_input_read(screen, idle, &observation)
                    .map(|read| read.0),
                expected,
                "{screen} {title}"
            );
        }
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
        inst.runtime = crate::session::View::Terminal;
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
        inst.runtime = crate::session::View::Terminal;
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
                owner: None,
            });
            inst.update_status_with_metadata(None, None);
            assert_eq!(inst.status, want, "{op:?} at {at}");
        }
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
    fn kept_viewer_status_ends_when_the_agent_returns_to_a_shell() {
        tmux::test_helpers::require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("kept viewer", home.path().to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        inst.status = Status::Running;
        let name = tmux::Session::generate_name(&inst.id, &inst.title);
        let frame = home.path().join("viewer.txt");
        std::fs::write(&frame, "showing detailed transcript · ctrl+o to toggle\n").unwrap();
        let _pane = spawn_pane(&name, "PS1='aoe-test$ ' exec bash --noprofile --norc -i");
        assert!(wait_for_pane(&name, "aoe-test$"));
        let pane = tmux::first_pane_id(&name).unwrap();
        let launch = format!("cat {}; cat", shell_quote(&frame));
        let typed = crate::tmux::tmux_command()
            .args(["send-keys", "-t", &pane, "-l", &launch])
            .output()
            .unwrap();
        assert!(typed.status.success());
        let entered = crate::tmux::tmux_command()
            .args(["send-keys", "-t", &pane, "Enter"])
            .output()
            .unwrap();
        assert!(entered.status.success());
        tmux::test_helpers::wait_for_pane_command(&pane, "cat");
        assert!(wait_for_pane(&name, "showing detailed transcript"));
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[name.as_str()]);
        let now = Timestamp::now().as_unix_secs();
        let active = live_pane_metadata(&name, "cat", Some(now - 1));
        inst.update_status_with_metadata_inner(Some(&active), Some(&name));
        assert_eq!(inst.detection.rule, Some("transcript_viewer"));
        assert_eq!(inst.status, Status::Running, "live viewer keeps its status");

        let sent = crate::tmux::tmux_command()
            .args(["send-keys", "-t", &pane, "C-d"])
            .output()
            .unwrap();
        assert!(sent.status.success());
        let shell = tmux::test_helpers::wait_for_pane_shell(&pane);
        assert!(wait_for_pane(&name, "aoe-test$"));
        let exited = live_pane_metadata(&name, &shell, Some(now));
        inst.update_status_with_metadata_inner(Some(&exited), Some(&name));
        assert_eq!(inst.detection.rule, Some("transcript_viewer"));
        assert_eq!(
            inst.status,
            Status::Error,
            "exited agent must not remain Running"
        );
        assert!(inst.detection.ended);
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
    /// title on another pane doesn't make an idle prompt read as running.
    #[test]
    #[serial_test::serial]
    fn a_pane_read_takes_that_panes_title() {
        let _home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let mut inst = Instance::new("aoe_test_pane_read_claude", "/tmp");
        inst.tool = "claude".into();
        inst.runtime = crate::session::View::Terminal;
        let session_name = tmux::Session::generate_name(&inst.id, &inst.title);
        let _guard = spawn_pane(&session_name, "exec cat");
        let first = format!("={session_name}:^");
        let titled = crate::tmux::tmux_command()
            .args(["select-pane", "-t", &first, "-T", "\u{2810} Working"])
            .status()
            .unwrap();
        assert!(titled.success(), "the first pane takes a working title");
        let pinned = crate::tmux::test_helpers::split_pane(
            &session_name,
            crate::tmux::test_helpers::INPUT_BOX_SCRIPT,
        );
        assert!(
            wait_for_pane(&pinned, "for shortcuts"),
            "the box never painted"
        );
        crate::tmux::refresh_session_cache();
        let session = tmux::Session::from_name(&session_name);
        let (status, rule) = inst
            .detect_pane_now(&inst.source_profile, &session, None, Some(&pinned))
            .expect("the agent has a manifest");
        assert_eq!(status, Some(Status::Idle), "{rule}");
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
        inst.runtime = crate::session::View::Terminal;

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
        polled.runtime = crate::session::View::Terminal;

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
        exited.runtime = crate::session::View::Terminal;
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
        once.runtime = crate::session::View::Terminal;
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
}
