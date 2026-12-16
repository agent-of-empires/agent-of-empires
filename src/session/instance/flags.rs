//! User-facing triage state: archive, trash, pin, snooze, unread,
//! and the idle bookkeeping they read.

use super::*;
use crate::session::config::PluginSessionCount;

/// Mutually-exclusive lifecycle bucket a session belongs to, computed by
/// `Instance::effective_bucket()`. Precedence is `Trashed > Archived >
/// Active`. Used to route a session into the right list (active sidebar,
/// archived fold, or trash view) and to filter the `GET /api/sessions`
/// response by `?state=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionBucket {
    Active,
    Archived,
    Trashed,
}

impl SessionBucket {
    /// Lowercase state name shared by the CLI and the runtime wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "live",
            Self::Archived => "archived",
            Self::Trashed => "trashed",
        }
    }
}

/// Why an archived or trashed session refuses to launch its agent or take input into a live pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StartBlocked {
    #[error("session is archived; unarchive it first")]
    Archived,
    #[error("session is in trash; restore it first")]
    Trashed,
}

impl StartBlocked {
    /// Stable machine-readable code for API error bodies.
    pub fn code(self) -> &'static str {
        match self {
            StartBlocked::Archived => "session_archived",
            StartBlocked::Trashed => "session_trashed",
        }
    }
}

/// A sandbox launch refused in `separate_login` mode while the shared credential its agent
/// needs holds none. `tool` is the session's tool, which `aoe sandbox login --tool` takes;
/// `credential` is the shared file the launch waits for. `profile` is the session's profile,
/// always named so a daemon serving another one logs in the right file; the CLI line leaves
/// it out when it is the default one, which the CLI runs under unless `-p` says otherwise.
/// `command` is the session's own command for the tool, set only when `--tool` alone would
/// log in another file than the one the launch waits for and `--command` with it reaches
/// that file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxLoginRequired {
    pub tool: String,
    pub credential: std::path::PathBuf,
    pub profile: Option<String>,
    pub command: Option<String>,
}

impl SandboxLoginRequired {
    /// Stable machine-readable code for API error bodies.
    pub const CODE: &'static str = "sandbox_login_required";

    /// The `aoe sandbox login` invocation that logs the launch's file in, quoted for a shell.
    /// A value starting with `-` is joined to its flag (`--tool=-x`), which clap would
    /// otherwise read as a flag of its own.
    pub fn login_command(&self) -> String {
        fn flag(line: &mut String, short: Option<&str>, long: &str, value: &str) {
            let quoted = shell_words::quote(value);
            match short {
                Some(short) if !value.starts_with('-') => {
                    line.push_str(&format!(" {short} {quoted}"));
                }
                _ if value.starts_with('-') => line.push_str(&format!(" {long}={quoted}")),
                _ => line.push_str(&format!(" {long} {quoted}")),
            }
        }
        let mut line = String::from("aoe sandbox login");
        if let Some(profile) = self
            .profile
            .as_ref()
            .filter(|profile| **profile != crate::session::config::effective_profile(""))
        {
            flag(&mut line, Some("-p"), "--profile", profile);
        }
        flag(&mut line, None, "--tool", &self.tool);
        if let Some(command) = &self.command {
            flag(&mut line, None, "--command", command);
        }
        line
    }
}

impl SandboxLoginRequired {
    /// The cause a launch error carries to clients that act on it.
    pub fn startup_cause(&self) -> crate::acp::state::StartupCause {
        crate::acp::state::StartupCause::SandboxLoginRequired {
            command: self.command.clone(),
            profile: self.profile.clone(),
        }
    }
}

impl std::fmt::Display for SandboxLoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sandbox login required for {}: run `{}`",
            self.tool,
            self.login_command()
        )
    }
}

impl std::error::Error for SandboxLoginRequired {}

/// A sandbox launch refused in `separate_login` mode because the active container runtime
/// cannot run the sandbox login helper, while the launch needs the login. Nothing can
/// satisfy the login there, so the launch fails at once instead of waiting for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, thiserror::Error)]
#[error(
    "sandbox.shared_credential is separate_login, which is not supported with Apple Container; use host_seed or Docker/Podman"
)]
pub struct SandboxLoginUnsupported;

impl SandboxLoginUnsupported {
    /// Stable machine-readable code for API error bodies.
    pub const CODE: &'static str = "sandbox_login_unsupported";

    /// The cause a launch error carries to clients that act on it: this one's when `error`
    /// is the refusal.
    pub fn cause_of(error: &anyhow::Error) -> Option<crate::acp::state::StartupCause> {
        error
            .downcast_ref::<Self>()
            .map(|_| crate::acp::state::StartupCause::SandboxLoginUnsupported)
    }
}

impl Instance {
    pub(crate) fn launch_is_finalized(&self) -> bool {
        !matches!(self.status, Status::Creating | Status::Deleting)
            && !self.lifecycle_reservation_is_owned(
                LifecycleOperation::Launch,
                self.lifecycle_generation,
            )
    }
    /// Archived and trashed sessions must be unarchived or restored before any
    /// path starts or resumes their agent. Snooze is not a block: it expires on its own.
    pub fn ensure_startable(&self) -> Result<(), StartBlocked> {
        match self.effective_bucket() {
            SessionBucket::Active => Ok(()),
            SessionBucket::Archived => Err(StartBlocked::Archived),
            SessionBucket::Trashed => Err(StartBlocked::Trashed),
        }
    }

    /// Stamp `last_accessed_at` to the current time AND wake the session
    /// from any sink state. Call this on user-initiated interactions
    /// (attach, send keys, etc.); every existing call site already does.
    ///
    /// Auto-unarchive/unsnooze/unignore: sending a message or attaching is the
    /// user explicitly saying "I care about this now." Leaving `archived_at`,
    /// `snoozed_until`, or `ignored_at` set after such interaction is
    /// incoherent; the row would render italic+dim at tier 99 even while live
    /// traffic flows.
    /// User rule (2026-04-23): "messaging should unarchive."
    ///
    /// `pinned_at` is preserved: a pin is a positive surfacing signal, not a
    /// sink state.
    pub fn touch_last_accessed(&mut self) {
        self.last_accessed_at = Some(Timestamp::now());
        self.archived_at = None;
        self.ignored_at = None;
        self.snoozed_until = None;
        self.idle_dormant_since = None;
    }

    /// Stamp recency after input reached a live pane. Callers stamp after releasing the lock
    /// `lock_for_input` held, so an archive or trash may have landed since; never clear it.
    pub fn touch_after_input(&mut self) {
        if self.ensure_startable().is_ok() {
            self.touch_last_accessed();
        } else {
            self.last_accessed_at = Some(Timestamp::now());
        }
    }

    /// Whether this session's structured view worker was auto-stopped for
    /// inactivity and should not be respawned by the reconciler until the
    /// user wakes it. See `idle_dormant_since` and #1689.
    pub fn is_idle_dormant(&self) -> bool {
        self.idle_dormant_since.is_some()
    }

    /// Mark the session dormant after its structured view worker was auto-stopped
    /// for inactivity. Idempotent: re-marking refreshes the timestamp.
    pub fn mark_idle_dormant(&mut self) {
        self.idle_dormant_since = Some(Timestamp::now());
    }

    /// Arm the first-turn claim before the turn can complete.
    pub(crate) fn arm_first_turn_handoff(&mut self, turn_key: &str) {
        self.first_turn_handoff = Some(FirstTurnHandoff {
            turn_key: turn_key.to_string(),
            delivered: false,
            started: false,
            delivered_at: None,
        });
    }

    /// Record that the armed turn reached the agent.
    pub(crate) fn mark_first_turn_delivered(&mut self) {
        if let Some(handoff) = self.first_turn_handoff.as_mut() {
            handoff.delivered = true;
            handoff.delivered_at = Some(std::time::Instant::now());
        }
    }

    /// Drop the claim for a turn whose delivery failed or was abandoned.
    pub(crate) fn abandon_first_turn_handoff(&mut self, turn_key: &str) {
        if self
            .first_turn_handoff
            .as_ref()
            .is_some_and(|handoff| handoff.turn_key == turn_key)
        {
            self.first_turn_handoff = None;
        }
    }

    /// Fold a structured status into the first-turn claim. A completion event after
    /// the turn was published ends the claim.
    pub(crate) fn note_structured_first_turn_status(&mut self) {
        let delivered = self
            .first_turn_handoff
            .as_ref()
            .is_some_and(|handoff| handoff.delivered);
        if !delivered {
            return;
        }
        match self.status {
            Status::Running | Status::Waiting => {
                if let Some(handoff) = self.first_turn_handoff.as_mut() {
                    handoff.started = true;
                }
            }
            Status::Idle | Status::Stopped | Status::Error | Status::Deleting => {
                self.first_turn_handoff = None;
            }
            _ => {}
        }
    }

    /// Fold a terminal poll into the first-turn claim. An `Idle` ends the claim
    /// after the turn was observed working, after a `Running`/`Waiting` baseline,
    /// or once the delivery bound expires; an early idle-looking poll before the
    /// turn starts keeps it. Statuses the poll cannot classify expire at the same
    /// bound.
    pub(crate) fn note_terminal_first_turn_status(&mut self, previous: Status) {
        let Some(handoff) = self.first_turn_handoff.as_ref() else {
            return;
        };
        if !handoff.delivered {
            return;
        }
        let started = handoff.started;
        let expired = handoff.expired();
        match self.status {
            Status::Running | Status::Waiting => {
                if let Some(handoff) = self.first_turn_handoff.as_mut() {
                    handoff.started = true;
                }
            }
            Status::Idle => {
                if started || matches!(previous, Status::Running | Status::Waiting) || expired {
                    self.first_turn_handoff = None;
                }
            }
            Status::Stopped | Status::Error | Status::Deleting => {
                self.first_turn_handoff = None;
            }
            _ => {
                if expired {
                    self.first_turn_handoff = None;
                }
            }
        }
    }

    /// Whether this session should render as "dormant" (worker auto-stopped
    /// for inactivity, resumable) rather than with its raw `status`. This is
    /// the single source of the deliberate-stop-vs-dormant precedence: a
    /// deliberate Stop also sets `idle_dormant_since` (see `stop_session`),
    /// so `Status::Stopped` must win here and keep showing the neutral
    /// "Stopped" dot; only a non-stopped row carrying the dormant marker
    /// (the idle-reaper's output) presents as dormant. The reaper only ever
    /// marks structured rows, so this is structured-only in practice. See
    /// #2250 and `idle_dormant_since`.
    pub fn is_shown_dormant(&self) -> bool {
        self.is_idle_dormant() && self.status != Status::Stopped
    }

    /// Mark the session archived. Archived sessions sink below the active rows
    /// and render in italic+dim style, but remain visible. Archive suppresses
    /// the attention signal rather than the signal clearing archive:
    /// `is_urgent` returns false while archived.
    ///
    /// Cleared by `unarchive`, by `touch_last_accessed`, and by `pin`; not by
    /// `snooze`.
    /// `merge_user_action_diff` mirrors those onto disk; #3465 was a status
    /// transition reaching that mirror without a user gesture.
    ///
    /// Mutual exclusion with `ignore`, `snooze`, and `pin`: archiving clears
    /// `ignored_at`, `snoozed_until`, and `pinned_at`. Archive
    /// is the strongest dismiss; keeping any other triage flag on a row
    /// the user just sunk produces contradictory state, and the web
    /// sidebar's tier comparator already assumes the server enforces a
    /// single active triage state (see `sidebarSort.ts` in #1581).
    ///
    /// Archived rows skip terminal status polling, so settle live statuses to
    /// Idle. Callers can record Stopped after runtime teardown.
    pub fn archive(&mut self) {
        super::forget_before_start_resolution(&self.id);
        self.archived_at = Some(Timestamp::now());
        self.ignored_at = None;
        self.snoozed_until = None;
        self.pinned_at = None;
        self.settle_archived_status();
    }

    /// Clear stale live statuses without replacing an explicit stopped state.
    pub(crate) fn settle_archived_status(&mut self) {
        if matches!(
            self.status,
            Status::Running | Status::Waiting | Status::Starting
        ) {
            self.status = Status::Idle;
        }
    }

    pub fn unarchive(&mut self) {
        self.archived_at = None;
        self.idle_dormant_since = None;
    }

    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    /// Rank among siblings under `SortOrder::Custom`: by the Daemon-derived `sort_index`,
    /// rows without one (not yet ranked by a snapshot) first, newest first.
    pub fn custom_order_key(&self) -> (bool, Option<u32>, std::cmp::Reverse<Timestamp>) {
        (
            self.sort_index.is_some(),
            self.sort_index,
            std::cmp::Reverse(self.created_at),
        )
    }

    /// Replace the idle entry, folding the old and the new one into `last_idle_at`, which never
    /// moves back.
    pub(crate) fn set_idle_entry(&mut self, at: Option<Timestamp>) {
        self.last_idle_at = self.last_idle_at.max(self.idle_entered_at).max(at);
        self.idle_entered_at = at;
    }

    /// The Last activity sort key: a session waiting on a question first, then a running one,
    /// then the rest, each tier by latest use. A dismissed session never leaves the last tier.
    pub fn last_activity_rank(&self) -> (u8, Timestamp) {
        let tier = match self.status {
            _ if self.is_dismissed() => 0,
            Status::Waiting => 2,
            Status::Running => 1,
            _ => 0,
        };
        (tier, self.last_activity_at())
    }

    /// The latest of creation, last access and any transition into idle, including a current idle entry a legacy row has not folded yet.
    pub fn last_activity_at(&self) -> Timestamp {
        [
            Some(self.created_at),
            self.last_accessed_at,
            self.last_idle_at,
            self.idle_entered_at,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(self.created_at)
    }

    /// Soft-delete the session into the trash bucket. Stops the live
    /// session (handled by the caller: ACP `shutdown`, optional tmux kill)
    /// but keeps every durable artifact so `untrash` can bring it back
    /// intact. A new trash lifecycle receives its own UUID; the
    /// sibling triage flags (`archived_at`, `snoozed_until`, `pinned_at`) are
    /// left untouched so restore is faithful.
    /// `effective_bucket()` makes trash win regardless. Idempotent.
    pub fn trash(&mut self) {
        super::forget_before_start_resolution(&self.id);
        if self.trashed_at.is_none() {
            self.trashed_at = Some(Timestamp::now());
            self.failed_purge = None;
            self.trash_lifecycle_id = Some(Uuid::new_v4().to_string());
        }
    }

    /// Restore a trashed session back to its prior bucket (active or
    /// archived, depending on the preserved sibling flags). Idempotent.
    pub fn untrash(&mut self) {
        self.trashed_at = None;
        self.failed_purge = None;
        self.trash_lifecycle_id = None;
    }

    /// Match a durable trash lifecycle independently of clock resolution.
    pub(crate) fn same_trash_lifecycle(&self, other: &Self) -> bool {
        self.trashed_at.is_some()
            && self.trashed_at == other.trashed_at
            && self.trash_lifecycle_id.is_some()
            && self.trash_lifecycle_id == other.trash_lifecycle_id
    }

    pub fn is_trashed(&self) -> bool {
        self.trashed_at.is_some()
    }

    /// Whether this session currently occupies a slot in its owning plugin's
    /// `MAX_ACTIVE_PLUGIN_SESSIONS` cap: actively running, or not parked by the user and not
    /// in one of the counted statuses. `is_trashed()` is checked first and wins outright: a
    /// trashed row never reaches `apply_status_intent` (which returns early on it), so nothing
    /// would ever clear a pending mark that outlived a trash. `plugin_revival_pending` then
    /// counts unconditionally ahead of the remaining archived/snoozed checks:
    /// `sessions.turn.send` sets it before waking a resting session, and the wake that follows
    /// clears those park flags moments later, so a target caught mid-wake by a concurrent
    /// count must not read as unparked-and-thus-uncounted.
    pub(crate) fn counts_toward_plugin_session_cap(&self, count: PluginSessionCount) -> bool {
        if self.is_trashed() {
            return false;
        }
        match count {
            // A Session left un-archived keeps its worktree and build cache, so
            // the slot stays taken until the user deletes or archives it.
            PluginSessionCount::Retained => !self.is_archived(),
            PluginSessionCount::Live => {
                self.plugin_revival_pending
                    || (!self.is_archived()
                        && !self.is_snoozed()
                        && matches!(
                            self.status,
                            Status::Creating | Status::Starting | Status::Running | Status::Waiting
                        ))
            }
        }
    }

    /// The mutually-exclusive lifecycle bucket a session renders in.
    /// Precedence is `Trashed > Archived > Active`: a trashed row never
    /// shows in active or archived views, and an archived row never shows
    /// in active views. Snooze and pin are orthogonal decorations
    /// within a bucket, not buckets of their own, so they are not consulted
    /// here. Use this instead of bare `!is_archived()` filters so trashed
    /// rows cannot leak into the active list.
    pub fn effective_bucket(&self) -> SessionBucket {
        if self.is_trashed() {
            SessionBucket::Trashed
        } else if self.is_archived() {
            SessionBucket::Archived
        } else {
            SessionBucket::Active
        }
    }

    /// Read the agent-raised urgent flag from `attention.json`. Sourced
    /// on-demand from `/tmp/aoe-hooks-<euid>/{id}/attention.json` so it picks up
    /// changes the running agent makes (via the `attention-urgent` script)
    /// without an Instance state mutation. Suppressed for archived, ignored,
    /// or snoozed rows so a sunk session can't claw its way back to the top.
    pub fn is_urgent(&self) -> bool {
        if self.is_archived() || self.is_snoozed() || self.is_ignored() {
            return false;
        }
        crate::hooks::read_hook_urgent(&self.id)
    }

    /// Temporarily defer this session for `minutes`; sets `snoozed_until`
    /// to `Timestamp::now() + minutes`. Behaves like a timed archive: the row
    /// sinks to tier 99, renders italic+dim with a `z ` prefix, and shows
    /// remaining time in the age column. When the timestamp expires the
    /// row rejoins the active rows automatically (next render
    /// tick); no timer task needed. Resolution of `minutes` happens at
    /// snooze time, not render time, so changing the config default mid-
    /// snooze does NOT extend currently-sleeping rows.
    ///
    /// Clears `ignored_at` and `pinned_at` for the same reason archive does:
    /// snooze is a sink state, and a pinned-yet-snoozed or ignored-yet-snoozed
    /// row is contradictory.
    pub fn snooze(&mut self, minutes: u32) {
        // Saturate: u32 minutes can pass the latest representable instant.
        self.snoozed_until = Some(
            Timestamp::now()
                .checked_add(crate::time::Duration::minutes(minutes as i64))
                .unwrap_or(Timestamp::MAX),
        );
        self.ignored_at = None;
        self.pinned_at = None;
    }

    pub fn unsnooze(&mut self) {
        self.snoozed_until = None;
    }

    /// Mark a managed session ignored: it stays live and present, but drops
    /// out of attention without becoming archived or trashed. Ignore is a
    /// sink state like snooze, so it clears a pin; the surface-state mutators
    /// clear the marker, and only explicit `unignore` or `reclaim_ownership`
    /// removes it otherwise.
    pub fn ignore(&mut self) {
        self.ignored_at.get_or_insert_with(Timestamp::now);
        self.pinned_at = None;
    }

    pub fn unignore(&mut self) {
        self.ignored_at = None;
    }

    pub fn is_ignored(&self) -> bool {
        self.ignored_at.is_some()
    }

    /// Take ownership back from the session that manages this one. Clears the
    /// manager link and the ignore marker atomically; the row, conversation
    /// binding, worktree, sandbox, and every unrelated triage timestamp stay
    /// untouched. Idempotent.
    pub fn reclaim_ownership(&mut self) {
        self.parent_session_id = None;
        self.ignored_at = None;
    }

    /// True if the session carries the unread marker.
    pub fn is_unread(&self) -> bool {
        self.unread
    }

    /// Mark the session unread. Used both by the auto-mark on a finished turn
    /// (`Running -> Idle`) and the manual "Mark as unread" action; the single
    /// state means there is no kind to preserve. Idempotent.
    pub fn mark_unread(&mut self) {
        self.unread = true;
    }

    /// Clear the unread marker. Used whenever the user engages with the
    /// session (open/attach, live-send, click, dwell) and by the explicit
    /// "Mark as read" action. Idempotent.
    pub fn mark_read(&mut self) {
        self.unread = false;
    }

    /// Manual toggle (`U`): read -> unread; unread -> read.
    pub fn toggle_unread(&mut self) {
        self.unread = !self.unread;
    }

    /// True if `snoozed_until` is set AND in the future. Expired snoozes
    /// return false so the row naturally rejoins the main sort on the next
    /// render; the stale timestamp stays on disk until the next mutation
    /// rewrites the session (harmless; `snoozed_until` is always compared
    /// against `Timestamp::now()`).
    pub fn is_snoozed(&self) -> bool {
        self.snoozed_until
            .map(|t| t > Timestamp::now())
            .unwrap_or(false)
    }

    /// `snoozed_until` only while the snooze is active; a persisted past date is not one.
    pub fn active_snoozed_until(&self) -> Option<Timestamp> {
        self.snoozed_until.filter(|t| *t > Timestamp::now())
    }

    /// Waiting on a person, in Error, flagged urgent, or finished and not yet seen (with the
    /// unread indicator on), and not put away. Differs from the web's `sessionNeedsAttention`:
    /// unread counts here, plugin attention does not.
    pub fn needs_you(&self) -> bool {
        !self.is_dismissed()
            && (matches!(
                self.status,
                crate::session::Status::Waiting | crate::session::Status::Error
            ) || self.is_urgent()
                || (crate::session::unread_enabled() && self.is_unread()))
    }

    /// Combined "don't bother me" sink-state check: trashed, snoozed,
    /// archived, or ignored. Callers that walk sessions looking for something
    /// to land on (e.g. the `w`/jump-to-next-attention passes) use this
    /// instead of the per-flag calls so a row in any sink state is uniformly
    /// excluded.
    pub fn is_dismissed(&self) -> bool {
        self.is_trashed() || self.is_snoozed() || self.is_archived() || self.is_ignored()
    }

    /// Remaining snooze duration, or `None` if the
    /// session isn't snoozed (or the timestamp has already expired).
    pub fn snooze_remaining(&self) -> Option<crate::time::Duration> {
        self.snoozed_until.and_then(|t| {
            let delta = t - Timestamp::now();
            if delta > crate::time::Duration::ZERO {
                Some(delta)
            } else {
                None
            }
        })
    }

    /// Mark this session pinned: every Client lifts it to the top of its
    /// header under every sort.
    ///
    /// Mutual exclusion with the sink states: pinning clears `archived_at`,
    /// `ignored_at`, and `snoozed_until`, since a pinned-yet-sunk row would
    /// contradict the point of pinning.
    pub fn pin(&mut self) {
        self.pinned_at = Some(Timestamp::now());
        self.archived_at = None;
        self.ignored_at = None;
        self.snoozed_until = None;
    }

    pub fn unpin(&mut self) {
        self.pinned_at = None;
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned_at.is_some()
    }

    /// Time elapsed since this session most recently transitioned into
    /// `Idle`. `None` for non-Idle sessions, sessions with a missing
    /// timestamp (legacy state), or sessions whose `idle_entered_at` is in
    /// the future (clock skew). Negative deltas are clamped away rather than
    /// returned as `Duration` since the conversion to `std::time::Duration` rejects them.
    pub fn idle_age(&self) -> Option<std::time::Duration> {
        if self.status != Status::Idle {
            return None;
        }
        let since = self.idle_entered_at?;
        std::time::Duration::try_from(Timestamp::now() - since).ok()
    }

    /// True iff this session should keep the machine awake: it is active
    /// (`Running`, `Waiting`, `Starting`, or `Creating`), or it went idle less
    /// than `window` ago. A session idle for `>= window` (or
    /// Stopped/Error/Unknown/Deleting) returns false, so the sleep-inhibit
    /// assertion may release. `Waiting`, `Starting`, and `Creating` all count
    /// as active unconditionally, so a session parked waiting for input, or
    /// one still starting or mid-create, holds sleep until it leaves that
    /// status: the predicate ages out only `Idle`, never these three. That is
    /// intentional for the opt-in v1, and nothing ages these three out:
    /// `Waiting` (an unanswered prompt) and `Creating` (a container, worktree,
    /// or submodule setup that never returns) can hold sleep indefinitely,
    /// while `Starting` is bounded by the ~3s `last_start_time` guard in
    /// `update_status_with_metadata_inner` and then re-resolves.
    pub fn has_recent_activity(&self, window: std::time::Duration) -> bool {
        matches!(
            self.status,
            Status::Running | Status::Waiting | Status::Starting | Status::Creating
        ) || matches!(self.idle_age(), Some(age) if age < window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst() -> Instance {
        Instance::new("test", "/tmp/test")
    }

    #[test]
    fn plugin_revival_pending_counts_unconditionally() {
        let mut i = inst();
        i.status = Status::Idle;
        assert!(!i.counts_toward_plugin_session_cap(PluginSessionCount::Live));

        i.plugin_revival_pending = true;
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Live));

        // `sessions.turn.send` marks pending before the wake that follows clears these; a
        // concurrent count caught in that gap must still see it as occupying a slot.
        i.archived_at = Some(Timestamp::now());
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Live));
        i.archived_at = None;
        i.snoozed_until = Some(Timestamp::now() + crate::time::Duration::hours(1));
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Live));
        i.snoozed_until = None;

        i.plugin_revival_pending = false;
        i.status = Status::Running;
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Live));

        i.status = Status::Idle;
        assert!(!i.counts_toward_plugin_session_cap(PluginSessionCount::Live));
    }

    /// A trashed row never reaches `apply_status_intent` (which returns early on it), so
    /// nothing would ever clear a pending mark that outlived a trash; `is_trashed()` must win
    /// outright rather than being masked by an unconditional pending check.
    #[test]
    fn trashed_wins_over_a_pending_plugin_revival() {
        let mut i = inst();
        i.status = Status::Idle;
        i.plugin_revival_pending = true;
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Live));

        i.trashed_at = Some(Timestamp::now());
        assert!(!i.counts_toward_plugin_session_cap(PluginSessionCount::Live));
    }

    /// `retained` keeps the slot for every Session the plugin still has: idle,
    /// snoozed, and even a finished run left un-archived all hold it, because
    /// each one keeps its worktree and build cache. Only delete (trash) and
    /// archive release it.
    #[test]
    fn retained_counts_every_session_until_it_is_archived_or_trashed() {
        let mut i = inst();
        for status in [Status::Idle, Status::Running, Status::Waiting] {
            i.status = status;
            assert!(
                i.counts_toward_plugin_session_cap(PluginSessionCount::Retained),
                "{status:?} should hold a slot"
            );
            assert_eq!(
                i.counts_toward_plugin_session_cap(PluginSessionCount::Live),
                matches!(status, Status::Running | Status::Waiting),
                "{status:?} under live"
            );
        }

        i.snoozed_until = Some(Timestamp::now() + crate::time::Duration::hours(1));
        assert!(i.counts_toward_plugin_session_cap(PluginSessionCount::Retained));
        i.snoozed_until = None;

        i.archive();
        assert!(!i.counts_toward_plugin_session_cap(PluginSessionCount::Retained));

        let mut trashed = inst();
        trashed.trash();
        assert!(!trashed.counts_toward_plugin_session_cap(PluginSessionCount::Retained));
    }

    /// `touch_last_accessed` is what `aoe send` and the TUI dispatch path
    /// call when the user interacts with a session. It must auto-wake
    /// archived and snoozed rows so sending a message to a sunk session
    /// brings it back.
    #[test]
    fn test_touch_last_accessed_clears_archived() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.archive();
        assert!(inst.is_archived());
        inst.touch_last_accessed();
        assert!(!inst.is_archived());
        assert!(inst.last_accessed_at.is_some());
    }

    /// Ignore is a sink state of its own: the managed row stays live and is not
    /// archived or trashed, and the surface-state mutators clear the marker.
    #[test]
    fn ignore_is_a_sink_state_without_archive_or_trash() {
        let mut inst = Instance::new("managed", "/tmp/managed");
        inst.parent_session_id = Some("manager".into());
        inst.pin();
        inst.ignore();
        let first = inst.ignored_at;
        inst.ignore();
        assert_eq!(inst.ignored_at, first, "re-ignoring keeps the timestamp");
        assert!(inst.is_ignored());
        assert!(!inst.is_archived());
        assert!(!inst.is_trashed());
        assert!(!inst.is_snoozed());
        assert!(
            !inst.is_pinned(),
            "ignore is a sink state and clears the pin"
        );
        assert!(inst.is_dismissed());

        inst.pin();
        assert!(
            !inst.is_ignored(),
            "pin surfaces the row and cancels ignore"
        );

        inst.ignore();
        inst.archive();
        assert!(inst.is_archived());
        assert!(!inst.is_ignored(), "archive takes precedence over ignore");

        inst.unarchive();
        inst.ignore();
        inst.snooze(30);
        assert!(
            !inst.is_ignored(),
            "snooze is a sink state and cancels ignore"
        );

        inst.ignore();
        inst.touch_last_accessed();
        assert!(
            !inst.is_ignored(),
            "direct user engagement wakes an ignored row"
        );
    }

    /// Reclaiming ownership is the explicit way back: it clears only the
    /// manager link and ignore marker, leaving the row and every other triage
    /// timestamp untouched.
    #[test]
    fn reclaim_ownership_preserves_row_and_unrelated_triage() {
        let mut inst = Instance::new("managed", "/tmp/managed");
        inst.id = "row-id".into();
        inst.parent_session_id = Some("manager".into());
        inst.ignore();
        inst.pinned_at = Some(Timestamp::now());
        inst.agent_session_id = Some("native-conversation".into());
        let created_at = inst.created_at;

        inst.reclaim_ownership();

        assert!(inst.parent_session_id.is_none());
        assert!(!inst.is_ignored());
        assert_eq!(inst.id, "row-id");
        assert_eq!(inst.created_at, created_at);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some("native-conversation")
        );
        assert!(inst.is_pinned());
        assert!(!inst.is_archived());
        assert!(!inst.is_trashed());
    }

    /// Old rows without the additive field load as not ignored.
    #[test]
    fn missing_ignored_at_deserializes_as_not_ignored() {
        let row = serde_json::json!({
            "id": "old-row",
            "title": "old",
            "project_path": "/repo",
            "created_at": "2026-01-01T00:00:00Z"
        });
        let inst: Instance = serde_json::from_value(row).expect("legacy row loads");
        assert!(!inst.is_ignored());
    }

    #[test]
    fn test_touch_last_accessed_clears_snooze() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.snooze(30);
        assert!(inst.is_snoozed());
        inst.touch_last_accessed();
        assert!(!inst.is_snoozed());
    }

    #[test]
    fn test_touch_last_accessed_clears_idle_dormant() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.mark_idle_dormant();
        assert!(inst.is_idle_dormant());
        inst.touch_last_accessed();
        assert!(!inst.is_idle_dormant());
    }

    #[test]
    fn test_unarchive_clears_idle_dormant() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.archive();
        inst.mark_idle_dormant();
        assert!(inst.is_archived());
        assert!(inst.is_idle_dormant());

        inst.unarchive();

        assert!(!inst.is_archived());
        assert!(
            !inst.is_idle_dormant(),
            "unarchive should wake sessions blocked by idle auto-stop"
        );
    }

    #[test]
    fn test_mark_unread_and_mark_read_are_idempotent() {
        let mut inst = Instance::new("test", "/tmp/test");
        assert!(!inst.is_unread());
        // read -> unread
        inst.mark_unread();
        assert!(inst.is_unread());
        // unread -> unread (idempotent)
        inst.mark_unread();
        assert!(inst.is_unread());
        // unread -> read
        inst.mark_read();
        assert!(!inst.is_unread());
        // read -> read (idempotent)
        inst.mark_read();
        assert!(!inst.is_unread());
    }

    #[test]
    fn test_toggle_unread_round_trips() {
        let mut inst = Instance::new("test", "/tmp/test");
        // read -> unread
        inst.toggle_unread();
        assert!(inst.is_unread());
        // unread -> read
        inst.toggle_unread();
        assert!(!inst.is_unread());
    }

    #[test]
    fn test_unread_serde_round_trip() {
        // Absent field deserializes to false (older sessions.json).
        let inst: Instance = serde_json::from_value(serde_json::json!({
            "id": "abc",
            "title": "t",
            "project_path": "/tmp",
            "tool": "claude",
            "status": "idle",
            "created_at": "2026-01-01T00:00:00Z",
        }))
        .expect("deserialize without unread");
        assert!(!inst.unread);

        // Round-trips when set, and is omitted when false.
        let mut set = Instance::new("t", "/tmp");
        set.unread = true;
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["unread"], serde_json::json!(true));
        let back: Instance = serde_json::from_value(json).unwrap();
        assert!(back.unread);

        let read = Instance::new("t", "/tmp");
        let json = serde_json::to_value(&read).unwrap();
        assert!(
            json.get("unread").is_none(),
            "false must skip serialization"
        );
    }

    #[test]
    fn test_mark_idle_dormant_sets_marker() {
        let mut inst = Instance::new("test", "/tmp/test");
        assert!(!inst.is_idle_dormant());
        inst.mark_idle_dormant();
        assert!(inst.is_idle_dormant());
        assert!(inst.idle_dormant_since.is_some());
    }

    #[test]
    fn test_is_shown_dormant_precedence() {
        // Idle + dormant marker: the idle-reaper's output, presents dormant.
        let mut idle_reaped = Instance::new("test", "/tmp/test");
        idle_reaped.status = Status::Idle;
        idle_reaped.mark_idle_dormant();
        assert!(idle_reaped.is_shown_dormant());

        // Stopped + dormant marker: a deliberate Stop (which also marks
        // dormant). Stopped must win so the row keeps the neutral "Stopped"
        // dot, not the dormant one. See #2250.
        let mut deliberate_stop = Instance::new("test", "/tmp/test");
        deliberate_stop.status = Status::Stopped;
        deliberate_stop.mark_idle_dormant();
        assert!(!deliberate_stop.is_shown_dormant());

        // Idle, no marker: a live idle session, unaffected.
        let mut live_idle = Instance::new("test", "/tmp/test");
        live_idle.status = Status::Idle;
        assert!(!live_idle.is_shown_dormant());

        // Running, no marker: live, unaffected.
        let mut running = Instance::new("test", "/tmp/test");
        running.status = Status::Running;
        assert!(!running.is_shown_dormant());
    }

    #[test]
    fn test_archive_clears_snooze() {
        // Direct mutator test (no merge): the data-layer contract is
        // that archive is mutually exclusive with every other triage
        // flag. The sidebar tier comparator in `sidebarSort.ts`
        // assumes the server enforces exactly one active state, so a
        // snooze-then-archive transition must leave only archive
        // behind. See #1581.
        let mut inst = Instance::new("s", "/tmp/x");
        inst.snooze(15);
        assert!(inst.is_snoozed());
        inst.archive();
        assert!(inst.is_archived());
        assert!(!inst.is_snoozed());
    }

    #[test]
    fn test_pin_clears_archive_and_snooze() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.archive();
        assert!(inst.is_archived());
        inst.pin();
        assert!(inst.is_pinned());
        assert!(!inst.is_archived());
        assert!(!inst.is_snoozed());

        inst.snooze(15);
        assert!(inst.is_snoozed());
        inst.pin();
        assert!(inst.is_pinned());
        assert!(!inst.is_snoozed());
    }

    #[test]
    fn test_archive_clears_pin() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.pin();
        assert!(inst.is_pinned());
        inst.archive();
        assert!(inst.is_archived());
        assert!(!inst.is_pinned());
    }

    #[test]
    fn test_trash_untrash_roundtrip() {
        let mut inst = Instance::new("s", "/tmp/x");
        assert!(!inst.is_trashed());
        assert_eq!(inst.effective_bucket(), SessionBucket::Active);

        inst.trash();
        assert!(inst.is_trashed());
        assert_eq!(inst.effective_bucket(), SessionBucket::Trashed);
        let back: Instance = serde_json::from_str(&serde_json::to_string(&inst).unwrap()).unwrap();
        assert!(back.is_trashed());
        assert!(inst.same_trash_lifecycle(&back));
        inst.trash();
        assert!(
            inst.same_trash_lifecycle(&back),
            "repeated trash is idempotent"
        );
        inst.untrash();
        assert!(inst.trash_lifecycle_id.is_none());
        assert!(!inst.is_trashed());
        assert_eq!(inst.effective_bucket(), SessionBucket::Active);
        inst.trash();
        inst.trashed_at = back.trashed_at;
        assert!(!inst.same_trash_lifecycle(&back));

        let mut archived = Instance::new("archived", "/tmp/x");
        archived.archive();
        assert_eq!(archived.effective_bucket(), SessionBucket::Archived);
        archived.trash();
        assert_eq!(archived.effective_bucket(), SessionBucket::Trashed);
        archived.untrash();
        assert_eq!(archived.effective_bucket(), SessionBucket::Archived);
    }

    #[test]
    fn failed_purge_is_invalidated_by_same_timestamp_retrash() {
        let mut row = Instance::new("failed", "/tmp/x");
        row.trash();
        row.record_failed_purge(true);
        let failed = row.failed_purge.clone();
        let stamp = row.trashed_at;
        row.untrash();
        assert!(row.failed_purge.is_none());
        row.trash();
        row.trashed_at = stamp;
        row.failed_purge = failed;
        assert_eq!(row.failed_purge_forced(), None);
        row.record_failed_purge(false);
        let loaded: Instance = serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(loaded.failed_purge_forced(), Some(false));
        assert!(row.same_trash_lifecycle(&loaded));
    }

    #[test]
    fn test_trash_preserves_sibling_triage_flags() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.pin();
        inst.trash();
        // Trash wins the bucket but leaves the decorations intact so
        // restore is faithful.
        assert_eq!(inst.effective_bucket(), SessionBucket::Trashed);
        assert!(inst.is_pinned(), "pin preserved across trash");

        inst.untrash();
        assert!(inst.is_pinned());
    }

    #[test]
    fn test_effective_bucket_trash_beats_archive() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.archive();
        assert_eq!(inst.effective_bucket(), SessionBucket::Archived);
        inst.trash();
        assert_eq!(
            inst.effective_bucket(),
            SessionBucket::Trashed,
            "trash takes precedence over archive in bucketing"
        );
        // archived_at is preserved, so restore returns to the archived bucket.
        assert!(inst.is_archived());
        inst.untrash();
        assert_eq!(inst.effective_bucket(), SessionBucket::Archived);
    }

    #[test]
    fn test_trashed_at_serde_roundtrip_and_default() {
        // A non-trashed instance omits trashed_at on the wire
        // (skip_serializing_if), so deserializing it exercises the
        // missing-field path that legacy rows hit: it must default to None,
        // which is why no migration is needed.
        let fresh = Instance::new("s", "/tmp/x");
        let fresh_json = serde_json::to_string(&fresh).expect("serialize fresh");
        assert!(
            !fresh_json.contains("trashed_at"),
            "None trashed_at must not be serialized"
        );
        let parsed: Instance = serde_json::from_str(&fresh_json).expect("parse fresh");
        assert!(!parsed.is_trashed(), "missing trashed_at => None");

        let mut inst = Instance::new("s", "/tmp/x");
        inst.trash();
        let json = serde_json::to_string(&inst).expect("serialize");
        let back: Instance = serde_json::from_str(&json).expect("round-trip");
        assert!(back.is_trashed());
    }

    #[test]
    fn test_snooze_clears_pin() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.pin();
        assert!(inst.is_pinned());
        inst.snooze(30);
        assert!(inst.is_snoozed());
        assert!(!inst.is_pinned());
    }

    #[test]
    fn last_activity_counts_a_legacy_idle_entry_not_yet_folded() {
        let mut inst = Instance::new("s", "/tmp/x");
        let idled = inst.created_at + crate::time::Duration::hours(1);
        inst.idle_entered_at = Some(idled);
        assert_eq!(inst.last_idle_at, None);
        assert_eq!(inst.last_activity_at(), idled);
    }

    #[test]
    fn last_activity_rank_keeps_a_dismissed_session_in_the_last_tier() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.status = Status::Waiting;
        assert_eq!(inst.last_activity_rank().0, 2);
        inst.snooze(30);
        assert_eq!(inst.last_activity_rank().0, 0, "snoozed");
        inst.unsnooze();
        inst.ignore();
        assert_eq!(inst.last_activity_rank().0, 0, "ignored");
    }

    #[test]
    fn last_activity_keeps_the_idle_entry_after_the_session_leaves_idle() {
        let mut inst = Instance::new("s", "/tmp/x");
        let idled = inst.created_at + crate::time::Duration::hours(1);
        inst.idle_entered_at = Some(idled);
        inst.set_idle_entry(None);
        assert_eq!(
            inst.last_idle_at,
            Some(idled),
            "a legacy entry not yet folded survives the exit"
        );
        assert_eq!(inst.last_activity_at(), idled);

        inst.set_idle_entry(Some(idled - crate::time::Duration::minutes(5)));
        assert_eq!(
            inst.last_idle_at,
            Some(idled),
            "an older entry never moves it back"
        );
    }

    #[test]
    fn test_touch_last_accessed_preserves_pin() {
        let mut inst = Instance::new("s", "/tmp/x");
        inst.pin();
        assert!(inst.is_pinned());
        inst.touch_last_accessed();
        // Pin is an explicit user surfacing signal, not a sink state.
        // User interaction (send, attach) must NOT clear it.
        assert!(inst.is_pinned());
    }

    #[test]
    fn test_idle_age_returns_none_for_non_idle() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Running;
        inst.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::seconds(60));
        // A Running session never has an idle age, even if a stale
        // `idle_entered_at` timestamp is sitting around (e.g. a transition
        // that bumped from Idle → Running but missed the cleanup path).
        assert_eq!(inst.idle_age(), None);
    }

    #[test]
    fn test_idle_age_returns_none_when_no_timestamp() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        inst.idle_entered_at = None;
        assert_eq!(inst.idle_age(), None);
    }

    #[test]
    fn test_idle_age_returns_positive_duration() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::seconds(5));
        let age = inst.idle_age().expect("idle age should be present");
        // Allow generous slack so the test isn't flaky on slow CI.
        assert!(age.as_secs() >= 4 && age.as_secs() <= 30);
    }

    #[test]
    fn test_idle_age_clamps_negative_to_none() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        // Future timestamp (clock skew, hand-crafted state). Converting a
        // negative duration to `std::time::Duration` returns Err, which we map to None so
        // the freshness logic sees "fully decayed" rather than panicking
        // or treating the session as freshly stopped.
        inst.idle_entered_at = Some(Timestamp::now() + crate::time::Duration::seconds(60));
        assert_eq!(inst.idle_age(), None);
    }

    #[test]
    fn test_has_recent_activity_active_statuses_are_true() {
        let window = std::time::Duration::from_secs(15 * 60);
        for status in [
            Status::Running,
            Status::Waiting,
            Status::Starting,
            Status::Creating,
        ] {
            let mut inst = Instance::new("test", "/tmp/test");
            inst.status = status;
            assert!(
                inst.has_recent_activity(window),
                "{status:?} should keep the machine awake"
            );
        }
    }

    #[test]
    fn test_has_recent_activity_inactive_statuses_are_false() {
        let window = std::time::Duration::from_secs(15 * 60);
        for status in [
            Status::Stopped,
            Status::Error,
            Status::Unknown,
            Status::Deleting,
        ] {
            let mut inst = Instance::new("test", "/tmp/test");
            inst.status = status;
            assert!(
                !inst.has_recent_activity(window),
                "{status:?} must not hold the sleep-inhibit assertion"
            );
        }
    }

    #[test]
    fn test_has_recent_activity_idle_within_window_is_true() {
        let window = std::time::Duration::from_secs(15 * 60);
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::seconds(60));
        assert!(inst.has_recent_activity(window));
    }

    #[test]
    fn test_has_recent_activity_idle_past_window_is_false() {
        let window = std::time::Duration::from_secs(15 * 60);
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        inst.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::minutes(30));
        assert!(!inst.has_recent_activity(window));
    }

    #[test]
    fn test_has_recent_activity_idle_without_timestamp_is_false() {
        let window = std::time::Duration::from_secs(15 * 60);
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Idle;
        inst.idle_entered_at = None;
        assert!(!inst.has_recent_activity(window));
    }
    #[test]
    fn archive_settles_live_interaction_status_to_idle() {
        for status in [Status::Running, Status::Waiting, Status::Starting] {
            let mut inst = Instance::new("test", "/tmp/test");
            inst.status = status;
            inst.archive();
            assert!(inst.is_archived());
            assert_eq!(
                inst.status,
                Status::Idle,
                "{status:?} cannot be true of a row whose tmux archive tore down"
            );
        }
    }

    #[test]
    fn archive_leaves_resting_statuses_alone() {
        for status in [
            Status::Idle,
            Status::Stopped,
            Status::Error,
            Status::Unknown,
        ] {
            let mut inst = Instance::new("test", "/tmp/test");
            inst.status = status;
            inst.archive();
            assert_eq!(inst.status, status, "{status:?} should survive archive");
        }
    }
}
