//! Making a pane ready to receive input before a send.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneReadiness {
    Ready,
    WaitingForIdleScreen,
    Unavailable,
    NotReady,
}

/// Outcome of `Instance::ensure_pane_ready`. Callers surface this so the user
/// knows what (if anything) happened on their behalf before a send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureReadyOutcome {
    /// Pane was already alive; no action taken.
    AlreadyAlive,
    /// Pane was dead (`#{pane_dead}=1`) and was respawned via the restart path.
    Respawned,
    /// Tmux session did not exist and was started via the resume-fallback
    /// path. Healthy resume and fresh launch both use this outcome;
    /// ambiguous probe failures use `ResumeFailed` instead.
    Started,
    /// Resume failed ambiguously while trying to start or respawn the pane.
    /// The durable sid remains stored for an explicit retry.
    ResumeFailed { sid: String },
    /// Readiness is unknown. No input may be sent on this outcome.
    Indeterminate { cause: LaunchIndeterminateCause },
}

/// Errors `ensure_pane_ready` can return. Separating transient lifecycle
/// states from real tmux failures lets HTTP callers map them to 409 (retry)
/// vs 500 (real failure) instead of lumping everything as a tmux error.
#[derive(Debug)]
pub enum EnsureReadyError {
    /// Instance is mid-lifecycle (Creating/Deleting). Caller should retry.
    Transient(Status),
    /// Instance is structured view-mode (no backing tmux pane); send is not supported.
    StructuredView,
    /// The pane needed a start, but the session is archived or trashed.
    Blocked(StartBlocked),
    /// Underlying tmux operation failed.
    Tmux(anyhow::Error),
}

impl From<anyhow::Error> for EnsureReadyError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast_ref::<StartBlocked>() {
            Some(blocked) => EnsureReadyError::Blocked(*blocked),
            None => EnsureReadyError::Tmux(error),
        }
    }
}

impl std::fmt::Display for EnsureReadyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnsureReadyError::Transient(status) => {
                write!(
                    f,
                    "Session is mid-lifecycle ({status:?}); cannot send right now"
                )
            }
            EnsureReadyError::StructuredView => write!(
                f,
                "Acp-mode sessions have no tmux pane; send is not supported"
            ),
            EnsureReadyError::Blocked(blocked) => write!(f, "{blocked}"),
            EnsureReadyError::Tmux(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EnsureReadyError {}

/// A peer purged the stored row while a caller still held its cached copy.
#[derive(Debug, thiserror::Error)]
#[error("session no longer exists")]
pub struct SessionGone;

impl Instance {
    /// Smart-send precondition: bring this session's tmux pane to a state
    /// where `send_keys_with_delay` is safe.
    ///
    /// Without this, a send to a dead pane silently writes keystrokes to a
    /// corpse with no agent to respond, and the user sees no error.
    ///
    /// Handles three states the caller would otherwise hit:
    /// - Tmux session missing: start from scratch via `start_with_size`.
    /// - Pane dead (`#{pane_dead}=1`): reuse the restart path (same path
    ///   E/F5 uses; well-tested).
    /// - Already alive: no-op.
    ///
    /// Bails on Creating/Deleting (transient lifecycle states) and on
    /// structured view-mode sessions (no backing tmux pane).
    ///
    /// On `Started` / `Respawned`, polls briefly so keystrokes don't race the
    /// agent's startup splash. An expired settling window returns `Indeterminate`;
    /// failed observation never establishes readiness.
    ///
    /// Latency: `AlreadyAlive` is ~tmux RTT. The `Respawned` path routes
    /// through `restart_with_size` -> `start_with_resume_fallback`, which
    /// on a dead resume-eligible pane can block for the resume probe window
    /// (~3s; see `start_with_resume_fallback` for the breakdown) plus up to
    /// 3s of `wait_for_pane_ready` polling.
    /// Smart-send, TUI Enter, and `aoe send` callers should size timeouts
    /// and spinner copy accordingly.
    ///
    /// Note: callers that mutate a clone (e.g. inside `spawn_blocking`) must
    /// sync the post-start state (`status`, `agent_session_id`,
    /// `last_start_time`, `last_error`) back onto the in-memory entry, since
    /// `finalize_launch` writes those fields and they would otherwise be
    /// dropped with the clone. See `apply_post_restart_sync`.
    pub fn ensure_pane_ready(&mut self) -> Result<EnsureReadyOutcome, EnsureReadyError> {
        self.ensure_pane_ready_with_size(None)
    }

    /// Like [`ensure_pane_ready`](Self::ensure_pane_ready), but seeds a
    /// freshly created or respawned pane at `size` (cols, rows) instead of
    /// letting tmux fall back to its 80x24 default.
    ///
    /// Live-send entry passes the visible preview-pane size here so the agent
    /// boots at the width it will be shown at. Without it the agent boots
    /// narrow (80 cols) and depends on a single post-boot `resize-window`
    /// SIGWINCH to grow into the live area. That SIGWINCH races the agent's
    /// startup: if it lands before the agent installs its resize handler the
    /// reflow is lost, and because the per-frame resize loop is deduped on the
    /// (already-correct) tmux window size, nothing re-issues it. The pane then
    /// stays pinned at ~80 cols (≈50% of a wide live area) until live mode is
    /// exited and re-entered. Booting at the right size sidesteps the race.
    ///
    /// `None` keeps tmux's default for callers with no target geometry.
    pub fn ensure_pane_ready_with_size(
        &mut self,
        size: Option<(u16, u16)>,
    ) -> Result<EnsureReadyOutcome, EnsureReadyError> {
        if matches!(self.status, Status::Creating | Status::Deleting) {
            return Err(EnsureReadyError::Transient(self.status));
        }
        if self.is_structured() {
            return Err(EnsureReadyError::StructuredView);
        }
        let session = self.tmux_session().map_err(EnsureReadyError::Tmux)?;
        let probe = crate::tmux::utils::probe_pane(session.name());
        if probe == crate::tmux::utils::PaneProbe::Unknown {
            return Ok(EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::ObservationFailed,
            });
        }
        if probe == crate::tmux::utils::PaneProbe::Missing {
            // Sends permit resume regardless of the automatic restart setting.
            let outcome =
                self.start_with_resume_fallback(size, false, ResumeAttemptPolicy::Allow)?;
            match outcome {
                StartOutcome::ResumeFailed { sid } => {
                    return Ok(EnsureReadyOutcome::ResumeFailed { sid });
                }
                StartOutcome::Indeterminate { cause } => {
                    return Ok(EnsureReadyOutcome::Indeterminate { cause });
                }
                StartOutcome::Resumed | StartOutcome::Fresh => {}
            }
            return Ok(match self.wait_for_pane_ready() {
                Ok(()) => {
                    self.sandbox_idle_required_generation = None;
                    EnsureReadyOutcome::Started
                }
                Err(cause) => EnsureReadyOutcome::Indeterminate { cause },
            });
        }
        if probe == crate::tmux::utils::PaneProbe::Dead {
            let outcome =
                self.start_with_resume_fallback(size, false, ResumeAttemptPolicy::Allow)?;
            match outcome {
                StartOutcome::ResumeFailed { sid } => {
                    return Ok(EnsureReadyOutcome::ResumeFailed { sid });
                }
                StartOutcome::Indeterminate { cause } => {
                    return Ok(EnsureReadyOutcome::Indeterminate { cause });
                }
                StartOutcome::Resumed | StartOutcome::Fresh => {}
            }
            return Ok(match self.wait_for_pane_ready() {
                Ok(()) => {
                    self.sandbox_idle_required_generation = None;
                    EnsureReadyOutcome::Respawned
                }
                Err(cause) => EnsureReadyOutcome::Indeterminate { cause },
            });
        }
        Ok(match self.positive_pane_readiness() {
            Ok(true) => {
                self.sandbox_idle_required_generation = None;
                EnsureReadyOutcome::AlreadyAlive
            }
            Ok(false) => EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::StabilizationExpired,
            },
            Err(error) => EnsureReadyOutcome::Indeterminate {
                cause: self.probe_failure_cause(error),
            },
        })
    }

    pub(super) fn positive_pane_readiness(&self) -> Result<bool> {
        let panes = crate::tmux::batch_pane_metadata()?;
        let Some((_, pane)) = crate::tmux::agent_pane_metadata_in(&panes, &self.id, &self.title)?
        else {
            return Ok(false);
        };
        self.pane_is_ready(pane, true)
    }

    pub fn pane_is_ready(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
    ) -> Result<bool> {
        Ok(self.pane_readiness(pane, trust_hook_status)? == PaneReadiness::Ready)
    }

    pub fn pane_readiness(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
    ) -> Result<PaneReadiness> {
        self.pane_readiness_before(
            pane,
            trust_hook_status,
            &crate::tmux::TmuxCommandDeadline::new(),
        )
    }

    /// Check liveness without requiring the foreground command to be an agent.
    pub fn pane_is_live(&self, pane: &crate::tmux::PaneMetadata) -> Result<bool> {
        if pane.pane_dead {
            return Ok(false);
        }
        anyhow::ensure!(
            self.unproven_native_birth_generation.is_none(),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        Ok(true)
    }

    fn sandbox_startup_screen_state_before(
        &self,
        pane: &crate::tmux::PaneMetadata,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<Option<super::status_update::ScreenIdleState>> {
        if !self.is_sandboxed() || self.sandbox_idle_required_generation.is_none() {
            return Ok(None);
        }
        let session = self.tmux_session()?;
        Ok(Some(
            self.screen_idle_state_before(&session, &pane.pane_id, deadline)
                .unwrap_or(super::status_update::ScreenIdleState::Unavailable),
        ))
    }

    fn pane_is_ready_before(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<bool> {
        Ok(self.pane_readiness_before(pane, trust_hook_status, deadline)? == PaneReadiness::Ready)
    }

    fn pane_readiness_before(
        &self,
        pane: &crate::tmux::PaneMetadata,
        trust_hook_status: bool,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Result<PaneReadiness> {
        if !self.pane_is_live(pane)? {
            return Ok(PaneReadiness::NotReady);
        }
        if self.expects_shell() || !self.launches_agent_for_terminal_pane() {
            return Ok(PaneReadiness::Ready);
        }
        match self.sandbox_startup_screen_state_before(pane, deadline)? {
            Some(super::status_update::ScreenIdleState::NotIdle) => {
                return Ok(PaneReadiness::WaitingForIdleScreen);
            }
            Some(super::status_update::ScreenIdleState::Unavailable) => {
                return Ok(PaneReadiness::Unavailable);
            }
            Some(super::status_update::ScreenIdleState::Idle) | None => {}
        }
        if pane.pane_current_command.as_deref().is_some_and(|command| {
            !crate::tmux::utils::is_pane_running_shell_command(
                command,
                pane.pane_start_command_is_protected,
            )
        }) {
            return Ok(PaneReadiness::Ready);
        }
        if trust_hook_status && self.current_launch_hook_status(pane, deadline).is_some() {
            return Ok(PaneReadiness::Ready);
        }
        anyhow::ensure!(
            pane.pane_current_command.is_some(),
            "Agent pane command is unknown"
        );
        Ok(PaneReadiness::NotReady)
    }

    fn current_launch_hook_status(
        &self,
        pane: &crate::tmux::PaneMetadata,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> Option<crate::session::Status> {
        let active = self.active_execution.as_ref()?;
        let binding = self.agent_session_binding.as_ref()?;
        let session_id = self.agent_session_id.as_deref()?;
        if active.binding.agent != self.tool
            || binding.session_id != session_id
            || !Self::execution_identity_matches(binding.execution.as_ref()?, &active.binding)
        {
            return None;
        }
        let status =
            crate::hooks::read_hook_status_for_launch(&self.id, &active.launch_id, session_id)?;
        let pid = pane.pane_pid?;
        let output = deadline
            .run(crate::tmux::tmux_query_command().args([
                "display-message",
                "-t",
                &pane.pane_id,
                "-p",
                "#{session_id}|#{pane_id}|#{pane_pid}|#{@aoe-hook-launch}",
            ]))
            .ok()?;
        let expected = format!(
            "{}|{}|{pid}|{pid}:{}",
            pane.session_id, pane.pane_id, active.launch_id
        );
        (output.status.success() && str::from_utf8(&output.stdout).ok()?.trim_end() == expected)
            .then_some(status)
    }

    /// Locks the stored row until input is delivered. Archived or trashed rows
    /// refuse input. With `Some(expected_generation)`, a replacement run is
    /// refused too; `None` checks only that the row still accepts input.
    /// Acquire this after `ensure_pane_ready`, which takes the same lock.
    pub fn lock_for_input(
        &self,
        expected_generation: Option<u64>,
    ) -> Result<crate::session::storage::StorageFlock> {
        let storage = crate::session::storage::Storage::new(
            &self.effective_profile(),
            self.resolve_file_watch(),
        )?;
        let lock = storage.acquire_instance_lifecycle_lock(&self.id)?;
        let Some(row) = storage.load()?.into_iter().find(|row| row.id == self.id) else {
            return Err(SessionGone.into());
        };
        row.ensure_startable()?;
        anyhow::ensure!(
            row.unproven_native_birth_generation.is_none(),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        anyhow::ensure!(
            expected_generation.is_none_or(|generation| generation == row.lifecycle_generation),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok(lock)
    }

    /// Wait up to three seconds for a newly born live pane to leave its boot shell.
    /// Missing, dead, unknown and still-settling panes remain indeterminate.
    pub fn wait_for_pane_ready(&self) -> Result<(), LaunchIndeterminateCause> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
        let tmux_deadline = crate::tmux::TmuxCommandDeadline::until(deadline);
        loop {
            let panes = crate::tmux::batch_pane_metadata_before(&tmux_deadline)
                .map_err(|error| self.probe_failure_cause(error))?;
            let Some((_, pane)) =
                crate::tmux::agent_pane_metadata_in(&panes, &self.id, &self.title)
                    .map_err(|error| self.probe_failure_cause(error))?
            else {
                return Err(LaunchIndeterminateCause::OwnershipUnproven);
            };
            let ready = self
                .pane_is_ready_before(pane, true, &tmux_deadline)
                .map_err(|error| self.probe_failure_cause(error))?;
            match readiness_retry_delay(
                ready,
                deadline.saturating_duration_since(std::time::Instant::now()),
            )? {
                Some(delay) => std::thread::sleep(delay),
                None => return Ok(()),
            }
        }
    }
}

fn readiness_retry_delay(
    ready: bool,
    remaining: std::time::Duration,
) -> Result<Option<std::time::Duration>, LaunchIndeterminateCause> {
    if ready {
        return Ok(None);
    }
    if remaining.is_zero() {
        return Err(LaunchIndeterminateCause::StabilizationExpired);
    }
    Ok(Some(remaining.min(std::time::Duration::from_millis(50))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_completed_readiness_probe_is_accepted_at_the_deadline() {
        let boundary = std::time::Duration::ZERO;
        assert!(matches!(readiness_retry_delay(true, boundary), Ok(None)));
        assert!(matches!(
            readiness_retry_delay(false, boundary),
            Err(LaunchIndeterminateCause::StabilizationExpired)
        ));
    }

    #[test]
    fn test_ensure_pane_ready_bails_on_creating() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.status = Status::Creating;
        match inst.ensure_pane_ready() {
            Err(EnsureReadyError::Transient(Status::Creating)) => {}
            other => panic!("expected Transient(Creating), got {other:?}"),
        }
    }

    #[test]
    fn test_ensure_pane_ready_bails_on_structured() {
        let mut inst = Instance::new("test", "/tmp/test");
        inst.runtime = View::Structured;
        match inst.ensure_pane_ready() {
            Err(EnsureReadyError::StructuredView) => {}
            other => panic!("expected StructuredView, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn cached_presence_never_makes_an_unknown_probe_ready() {
        if std::env::var_os("AOE_TEST_READY_UNKNOWN_CHILD").is_none() {
            crate::tmux::test_helpers::require_tmux!();
            let root = tempfile::tempdir().unwrap();
            let not_directory = root.path().join("not-directory");
            std::fs::write(&not_directory, b"not a socket directory").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "session::instance::ready::tests::cached_presence_never_makes_an_unknown_probe_ready",
                    "--nocapture",
                ])
                .env("AOE_TEST_READY_UNKNOWN_CHILD", "1")
                .env("AOE_TMUX_SOCKET", not_directory.join("socket"))
                .env("HOME", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"));
            let output =
                crate::process::run_with_timeout(&mut child, crate::tmux::TMUX_COMMAND_TIMEOUT * 3)
                    .unwrap()
                    .expect("private unknown-probe test must complete");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut instance = Instance::new("cached-unknown-readiness", root.path().to_str().unwrap());
        instance.status = Status::Running;
        let session = instance.tmux_session().unwrap();
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Unknown
        );
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session.name()]);
        assert!(
            session.exists(),
            "the stale positive cache must be established"
        );
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::ObservationFailed,
            }
        );
        assert_eq!(instance.status, Status::Running);
        assert_eq!(instance.last_start_time, None);
    }

    #[test]
    #[serial_test::serial]
    fn sandboxed_startup_retry_waits_for_idle_evidence_without_relaunch() {
        crate::tmux::test_helpers::require_tmux!();
        let Ok(python) = which::which("python3") else {
            crate::test_require::skip_or_fail("python3 not available");
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut instance = Instance::new("sandbox-ready-retry", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "sandbox-ready-retry".into();
        instance.status = Status::Starting;
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine".to_string(),
            container_name: "sandbox-ready-retry".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let script = root.path().join("ready_probe.py");
        let trigger = root.path().join("idle-evidence");
        std::fs::write(
            &script,
            "import pathlib, sys, time\nsys.stdout.write('working\\n'); sys.stdout.flush()\ntrigger = pathlib.Path(sys.argv[1])\nwhile not trigger.exists(): time.sleep(0.02)\nsys.stdout.write('────────\\n❯ \\n────────\\n'); sys.stdout.flush()\ntime.sleep(60)\n",
        )
        .unwrap();
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        let launch = format!(
            "{} {} {}",
            crate::session::environment::shell_escape_script_word(&python.to_string_lossy()),
            crate::session::environment::shell_escape_script_word(&script.to_string_lossy()),
            crate::session::environment::shell_escape_script_word(&trigger.to_string_lossy())
        );
        let mut args = vec![
            "new-session".to_string(),
            "-d".to_string(),
            "-s".to_string(),
            name.clone(),
            launch,
        ];
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .status()
            .unwrap()
            .success());
        let pane_id = crate::tmux::test_helpers::only_pane_id(&name);
        let tmux_session = crate::tmux::Session::from_name(&name);
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while tmux_session
            .capture_pane_at(&pane_id, 0)
            .is_none_or(|screen| !screen.contains("working"))
        {
            assert!(
                std::time::Instant::now() < ready_deadline,
                "fixture output never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = crate::tmux::test_helpers::pane_field(&pane_id, "#{pane_pid}")
            .parse::<u32>()
            .unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .unwrap();
        let conversation = instance.conversation_state();
        let generation = instance.lifecycle_generation;
        instance.sandbox_idle_required_generation = Some(generation);
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::StabilizationExpired,
            }
        );
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let advanced_generation = generation + 1;
        storage
            .update(|rows, _| {
                rows[0].lifecycle_generation = advanced_generation;
                Ok(())
            })
            .unwrap();
        instance = storage.load().unwrap().remove(0);
        let panes = crate::tmux::batch_pane_metadata().unwrap();
        let (_, pane) = crate::tmux::agent_pane_metadata_in(&panes, &instance.id, &instance.title)
            .unwrap()
            .unwrap();
        let pane = pane.clone();
        instance.update_status_with_metadata(Some(&pane), Some(&name));
        assert_ne!(instance.status, Status::Starting);
        assert_eq!(instance.sandbox_idle_required_generation, Some(generation));
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate {
                cause: LaunchIndeterminateCause::StabilizationExpired,
            }
        );
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane_id);
        assert_eq!(
            crate::tmux::test_helpers::pane_field(&pane_id, "#{pane_pid}")
                .parse::<u32>()
                .unwrap(),
            pid
        );
        assert_eq!(instance.conversation_state(), conversation);
        assert_eq!(instance.lifecycle_generation, advanced_generation);
        assert_eq!(
            crate::process::process_birth_identity(pid)
                .unwrap()
                .as_ref(),
            Some(&birth)
        );
        std::fs::write(&trigger, b"go").unwrap();
        let session = crate::tmux::Session::from_name(&name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while instance.screen_reads_idle(&session, &pane_id) != Some(true) {
            assert!(
                std::time::Instant::now() < deadline,
                "idle screen never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        instance.sandbox_idle_required_generation = Some(advanced_generation);
        let (target, ready) = instance.capture_terminal_start_target().unwrap();
        assert!(target.is_none());
        assert!(ready);
        assert_eq!(instance.sandbox_idle_required_generation, None);
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::AlreadyAlive
        );
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane_id);
        assert_eq!(
            crate::tmux::test_helpers::pane_field(&pane_id, "#{pane_pid}")
                .parse::<u32>()
                .unwrap(),
            pid
        );
        assert_eq!(instance.conversation_state(), conversation);
        assert_eq!(instance.lifecycle_generation, advanced_generation);
        assert_eq!(instance.sandbox_idle_required_generation, None);
        assert_eq!(
            crate::process::process_birth_identity(pid)
                .unwrap()
                .as_ref(),
            Some(&birth)
        );
    }

    #[test]
    fn pending_sandbox_idle_hold_requires_available_idle_detector() {
        let mut instance = Instance::new("missing-idle-detector", "/tmp/missing-idle-detector");
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.detect_as = "missing-idle-detector".into();
        instance.status = Status::Starting;
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine".to_string(),
            container_name: "missing-idle-detector".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        instance.sandbox_idle_required_generation = Some(1);
        let pane = crate::tmux::PaneMetadata {
            server: None,
            session_id: "$1".into(),
            pane_id: "%1".into(),
            session_kind: None,
            tool_owner: crate::tmux::ToolPaneOwner::Unmarked,
            pane_dead: false,
            pane_current_command: Some("agent".into()),
            pane_start_command_is_protected: false,
            pane_pid: Some(42),
            first_window: true,
            pane_title: None,
            window_activity: None,
            window_size: None,
        };
        assert_eq!(
            instance.pane_readiness(&pane, true).unwrap(),
            PaneReadiness::Unavailable
        );
        assert_eq!(instance.sandbox_idle_required_generation, Some(1));
    }

    #[test]
    fn pending_sandbox_idle_hold_does_not_mask_a_dead_pane() {
        let mut instance = Instance::new("dead-pending-idle", "/tmp/dead-pending-idle");
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.status = Status::Starting;
        instance.sandbox_idle_required_generation = Some(1);
        let pane = crate::tmux::PaneMetadata {
            server: None,
            session_id: "$1".into(),
            pane_id: "%1".into(),
            session_kind: None,
            tool_owner: crate::tmux::ToolPaneOwner::Unmarked,
            pane_dead: true,
            pane_current_command: Some("python3".into()),
            pane_start_command_is_protected: false,
            pane_pid: None,
            first_window: true,
            pane_title: None,
            window_activity: None,
            window_size: None,
        };
        assert_eq!(
            instance.pane_readiness(&pane, true).unwrap(),
            PaneReadiness::NotReady
        );
    }

    #[test]
    #[serial_test::serial]
    fn alive_boot_shell_requires_positive_readiness_before_reuse() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let mut instance = Instance::new("unsettled-readiness", root.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.source_profile = "unsettled-readiness".into();
        instance.status = Status::Starting;
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "/bin/sh",])
            .status()
            .unwrap()
            .success());
        let pane = crate::tmux::test_helpers::only_pane_id(&name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let panes = crate::tmux::batch_pane_metadata().unwrap();
            let (_, observed) =
                crate::tmux::agent_pane_metadata_in(&panes, &instance.id, &instance.title)
                    .expect("unambiguous boot-shell target")
                    .expect("the boot shell must appear in the readiness batch");
            assert_eq!(observed.pane_id, pane);
            if !observed.pane_dead
                && observed.pane_pid.is_some()
                && observed
                    .pane_current_command
                    .as_deref()
                    .is_some_and(|command| {
                        crate::tmux::utils::is_pane_running_shell_command(
                            command,
                            observed.pane_start_command_is_protected,
                        )
                    })
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the controlled unprotected boot shell did not become observable: {:?}",
                observed.pane_current_command
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::Indeterminate { .. }
        ));
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
        for command in ["sh", "custom-wrapper"] {
            instance.command = command.into();
            assert_eq!(
                instance.ensure_pane_ready().unwrap(),
                EnsureReadyOutcome::AlreadyAlive,
                "a live shell is usable when the configured command is {command}"
            );
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
        }
        instance.command = "claude".into();
        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exec sleep 60",])
            .status()
            .unwrap()
            .success());
        crate::tmux::test_helpers::wait_for_pane_command(&pane, "sleep");
        assert_eq!(
            instance.ensure_pane_ready().unwrap(),
            EnsureReadyOutcome::AlreadyAlive
        );
        assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), pane);
    }

    #[test]
    #[serial_test::serial]
    fn missing_pane_with_positive_cache_requires_a_real_launch() {
        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.agent_hooks = false;
            config.session.smart_rename = false;
        })
        .unwrap();
        let mut instance = Instance::new("missing-positive-cache", root.path().to_str().unwrap());
        instance.tool = "bash".into();
        instance.command = "bash".into();
        instance.source_profile = "missing-positive-cache".into();
        let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let session = instance.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
        let cache = crate::tmux::SessionCacheGuard::capture();
        cache.force_present(&[session.name()]);
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Missing
        );
        let outcome = instance.ensure_pane_ready().unwrap();
        assert_eq!(
            crate::tmux::utils::probe_pane(session.name()),
            crate::tmux::utils::PaneProbe::Alive,
            "successful ensure must create a physical pane, not trust cached presence: {outcome:?}"
        );
        assert!(matches!(outcome, EnsureReadyOutcome::Started));
    }
}
