//! Names a Session of this Daemon with `session::smart_rename` and publishes the new title.

use crate::server::AppState;
use crate::session::smart_rename::{
    apply_title_outcome, build_prompt, check_eligible_with_declarations, compute_terminal_rename,
    resolve_oneshot_target, resolve_smart_rename_config, run_oneshot, sanitize_title,
    title_is_auto_overwritable, SkipReason, SmartRenameInput,
};
use aoe_daemon_client::deadlines::{RENAME_DEADLINE, RENAME_ONESHOT_TIMEOUT as ONESHOT_TIMEOUT};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

/// Should this ACP broadcast event trigger a smart-rename one-shot for its
/// session? Cheap sync predicate: reason-allowlists `prompt_complete` (all
/// other `Stopped` reasons like `user_stopped`, `rate_limited`,
/// `agent_unresponsive`, `reattach_idle` are either not turn boundaries or
/// states where auto-renaming would be intrusive), and short-circuits on
/// the two per-session gates so the listener drops non-matching events
/// before touching the event store or spawning a task. See #2348.
pub fn should_trigger_smart_rename(
    event: &crate::acp::state::Event,
    session_id: &str,
    attempted: &HashSet<String>,
    inflight: &HashSet<String>,
) -> bool {
    let is_clean_stop = matches!(
        event,
        crate::acp::state::Event::Stopped { reason, .. } if reason == "prompt_complete"
    );
    is_clean_stop && !attempted.contains(session_id) && !inflight.contains(session_id)
}

/// Whether a one-shot has already been attempted for this session this
/// process lifetime. Shared by the turn-end firing site and the manual
/// action so a fire after an attempt that already produced output no-ops.
fn attempted_contains(state: &AppState, session_id: &str) -> bool {
    state
        .smart_rename_attempted
        .lock()
        .expect("smart_rename_attempted poisoned")
        .contains(session_id)
}

/// Marks a session as having an in-flight one-shot rename so a burst of
/// rapid first prompts cannot spawn concurrent title generators. Removed on
/// drop, so every exit path (including early returns) releases it.
struct InflightGuard<'a> {
    state: &'a AppState,
    id: String,
}

impl<'a> InflightGuard<'a> {
    fn acquire(state: &'a AppState, id: &str) -> Option<Self> {
        let mut guard = state
            .smart_rename_inflight
            .lock()
            .expect("smart_rename_inflight poisoned");
        let id = id.to_string();
        if !guard.insert(id.clone()) {
            return None;
        }
        drop(guard);
        state.runtime.bump_projection();
        Some(Self { state, id })
    }
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.smart_rename_inflight.lock() {
            guard.remove(&self.id);
        }
        self.state.runtime.bump_projection();
    }
}

/// Why a structured rename left the title unchanged; each carries a user-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartRenameError {
    /// Nothing ran or nothing could be applied.
    Skipped(String),
    /// The one-shot ran, or the write was attempted, and failed.
    Failed(String),
    /// `RENAME_DEADLINE` passed while queued for a slot or in the one-shot.
    TimedOut,
}

impl std::fmt::Display for SmartRenameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skipped(m) | Self::Failed(m) => f.write_str(m),
            Self::TimedOut => write!(
                f,
                "Auto-name timed out after {}s; other sessions may be naming. Try again shortly.",
                RENAME_DEADLINE.as_secs()
            ),
        }
    }
}

impl std::error::Error for SmartRenameError {}

impl From<anyhow::Error> for SmartRenameError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("Couldn't save the title: {error}"))
    }
}

fn skipped(message: &str) -> SmartRenameError {
    SmartRenameError::Skipped(message.to_string())
}

/// Auto-rename a structured-view session from its first turn. `Ok` only once the title is
/// persisted (or already equal).
pub async fn try_smart_rename(
    state: Arc<AppState>,
    session_id: String,
    input: SmartRenameInput,
    force: bool,
) -> Result<(), SmartRenameError> {
    run_structured_smart_rename(state, session_id, input, force, None).await
}

pub(crate) struct RenameBasis {
    profile: String,
    title: String,
    structured: bool,
    store: Option<crate::session::Storage>,
}

impl RenameBasis {
    pub(crate) fn new(profile: String, title: String, structured: bool) -> Self {
        Self {
            profile,
            title,
            structured,
            store: None,
        }
    }

    fn matches(&self, profile: &str, title: &str, structured: bool) -> bool {
        self.profile == profile && self.title == title && self.structured == structured
    }
}

pub(crate) async fn run_structured_smart_rename(
    state: Arc<AppState>,
    session_id: String,
    input: SmartRenameInput,
    force: bool,
    basis: Option<RenameBasis>,
) -> Result<(), SmartRenameError> {
    if input.first_user_prompt.trim().is_empty() {
        return Err(skipped("No prompt to name this session from yet"));
    }

    // Internal attempted gate. With two firing sites (the listener at
    // turn-end and the manual action), call-site gating alone is not
    // enough. A session that already produced a one-shot answer (even one
    // the sanitizer rejected) must not be retried.
    if attempted_contains(&state, &session_id) {
        return Err(skipped("This session was already auto-named"));
    }

    let Some((
        profile,
        tool,
        command,
        project_path,
        config_path,
        repo_path,
        sandboxed,
        container_workdir,
        title,
        structured,
        scratch,
    )) = ({
        let instances = state.instances.read().await;
        instances.iter().find(|i| i.id == session_id).map(|i| {
            (
                i.source_profile.clone(),
                i.tool.clone(),
                i.command.clone(),
                i.project_path.clone(),
                i.repo_config_path().to_path_buf(),
                i.repo_path().to_string(),
                i.is_sandboxed(),
                i.container_workdir(),
                i.title.clone(),
                i.is_structured(),
                i.scratch,
            )
        })
    })
    else {
        return Err(skipped("Session not found"));
    };

    if basis
        .as_ref()
        .is_some_and(|basis| !basis.matches(&profile, &title, structured))
    {
        return Err(skipped("Session changed while it was being named"));
    }

    let resolved = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
        &profile,
        &config_path,
    );
    let smart_rename_override = crate::session::projects::resolve_smart_rename_override(
        &profile,
        scratch,
        Path::new(&repo_path),
        &resolved.session,
    );
    let cfg = resolve_smart_rename_config(&resolved.session, smart_rename_override);
    let agent = match check_eligible_with_declarations(
        structured,
        cfg.setting_on || force,
        force,
        &title,
        &tool,
        cfg.rename_agent,
        sandboxed,
        &command,
        &resolved.session,
    ) {
        Ok(agent) => agent,
        Err(reason) => {
            tracing::debug!(target: "smart_rename", session = %session_id, tool = %tool, reason = reason.as_str(), "skip");
            return Err(skipped(reason.user_message()));
        }
    };

    let Some(_guard) = InflightGuard::acquire(&state, &session_id) else {
        return Err(skipped("Auto-name is already running for this session"));
    };

    // Re-check attempted after taking the inflight slot: another task may have completed and
    // marked this session between the entry check and acquiring the guard.
    if attempted_contains(&state, &session_id) {
        return Err(skipped("This session was already auto-named"));
    }

    let prompt = build_prompt(&input.context);
    let Some(argv) = agent.argv(&prompt, Some(cfg.rename_model)) else {
        return Err(skipped(SkipReason::NoOneshot.user_message()));
    };

    let Some(target) = resolve_oneshot_target(
        &session_id,
        sandboxed,
        &container_workdir,
        &project_path,
        argv,
    )
    .await
    else {
        // Container not usable right now: transient, so leave the session
        // un-attempted for a later turn.
        return Err(skipped(
            "The session's sandbox container is not usable right now",
        ));
    };
    // Only the queue and the one-shot are bounded: the title write below must finish once
    // started, or a late `spawn_blocking` write could land after the caller saw a timeout.
    // A failure leaves the session un-attempted so a later turn can retry.
    let raw = tokio::time::timeout(RENAME_DEADLINE, async {
        let _permit = state
            .smart_rename_semaphore
            .acquire()
            .await
            .map_err(|_| skipped("Server is shutting down"))?;
        run_oneshot(
            &session_id,
            &profile,
            &target.argv,
            &target.cwd,
            ONESHOT_TIMEOUT,
        )
        .await
        .map_err(SmartRenameError::Failed)
    })
    .await
    .map_err(|_| SmartRenameError::TimedOut)??;

    // The agent produced output (usable or not).
    {
        let mut attempted = state
            .smart_rename_attempted
            .lock()
            .expect("smart_rename_attempted poisoned");
        if !attempted.insert(session_id.clone()) {
            return Err(skipped("This session was already auto-named"));
        }
    }
    state.runtime.bump_projection();
    let Some(new_title) = sanitize_title(&raw, &input.first_user_prompt) else {
        tracing::debug!(target: "smart_rename", session = %session_id, "skip: agent output not a usable title");
        return Err(SmartRenameError::Failed(
            "The agent's reply was not a usable title".to_string(),
        ));
    };

    apply_auto_title(&state, &session_id, &profile, Some(new_title), force, basis).await
}

async fn apply_auto_title(
    state: &Arc<AppState>,
    id: &str,
    profile: &str,
    new_title: Option<String>,
    force: bool,
    mut basis: Option<RenameBasis>,
) -> Result<(), SmartRenameError> {
    if basis.as_ref().is_some_and(|basis| basis.profile != profile) {
        return Err(skipped("Session changed while it was being named"));
    }
    let namespace = state.profile_namespace.read().await;
    if !state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == id && row.source_profile == profile)
    {
        return Err(skipped("Session not found"));
    }
    let lock = state.instance_lock(id).await;
    let serialized = lock.lock().await;
    let profile_owned = profile.to_owned();
    let id_owned = id.to_owned();
    let file_watch = state.file_watch.clone();
    let failure_health = || crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec![profile.to_owned()],
    };
    let bound_store = basis.as_mut().and_then(|basis| basis.store.take());
    let terminal_helper = bound_store.is_some();
    let locked = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let storage = match bound_store {
            Some(storage) => storage.with_file_watch(file_watch),
            None => crate::session::Storage::open(&profile_owned, file_watch)?,
        };
        let identity = crate::session::acquire_session_identity_lock()?;
        let title = crate::session::acquire_session_title_lock(&id_owned)?;
        let lifecycle = storage.acquire_instance_lifecycle_lock(&id_owned)?;
        Ok((storage, identity, title, lifecycle, id_owned))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let (storage, identity, title, lifecycle, id_owned) = match locked {
        Ok(locked) => locked,
        Err(error) => {
            state.mark_reload_failure(failure_health()).await;
            return Err(error.into());
        }
    };
    let reload = state.session_service.disk_reload_guard().await;
    let (storage, transition, reload) = tokio::task::spawn_blocking(move || {
        let transition = storage.acquire_write_transition()?;
        Ok::<_, anyhow::Error>((storage, transition, reload))
    })
    .await
    .map_err(anyhow::Error::from)??;
    let publication = state.publication.write().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(SmartRenameError::Failed(
            "Runtime state is unavailable".into(),
        ));
    }
    let committed = tokio::task::spawn_blocking(move || {
        transition
            .update_with_snapshot(&storage, |instances, _groups| {
                let outcome = (|| {
                    let mut matches = instances
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| row.id == id_owned);
                    let Some((index, instance)) = matches.next() else {
                        return Err(skipped("Session not found"));
                    };
                    if basis.as_ref().is_some_and(|basis| {
                        matches.next().is_some()
                            || instance.title != basis.title
                            || instance.is_structured() != basis.structured
                    }) {
                        return Err(skipped("Session changed while it was being named"));
                    }
                    if let Some(title) = new_title.as_deref() {
                        let same = instance.title == title;
                        if !same && !title_is_auto_overwritable(instance, force) {
                            return Err(skipped("Session was renamed in the meantime"));
                        }
                        let duplicate = !same
                            && crate::session::rename_transaction::ensure_unique_title(
                                instances, instance, title,
                            )
                            .is_err();
                        if same || duplicate {
                            if terminal_helper {
                                instances[index].smart_rename_attempted = true;
                            }
                            if duplicate {
                                return Err(SmartRenameError::Skipped(format!(
                                    "Another session in this folder is already titled \"{title}\""
                                )));
                            }
                            return Ok(None);
                        }
                    }
                    Ok(apply_title_outcome(instances, &id_owned, new_title, force))
                })();
                Ok(outcome)
            })
            .map(|(rekey, rows, groups)| {
                (rekey, rows, groups, id_owned, (storage, transition, reload))
            })
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let (rekey, rows, groups, id_owned, prepared) = match committed {
        Ok(committed) => committed,
        Err(error) => {
            *state.canonical_health.write().await = failure_health();
            state.runtime.request_publish();
            return Err(error.into());
        }
    };
    if let Err(error) = crate::server::reload::adopt_committed_profiles(
        state,
        [(profile, rows, groups)],
        |_| None,
        &prepared.2,
        &publication,
    )
    .await
    {
        *state.canonical_health.write().await = error.health.clone();
        state.runtime.request_publish();
        return Err(SmartRenameError::Failed(format!(
            "Couldn't save the title: {error}"
        )));
    }
    drop(publication);
    drop(prepared);
    drop(identity);
    let (rekey, outcome) = match rekey {
        Ok(rekey) => (rekey, Ok(())),
        Err(error) => (None, Err(error)),
    };
    if let Some((old, new)) = rekey {
        let warning = match tokio::task::spawn_blocking(move || {
            crate::session::rename_transaction::rekey_tmux(&id_owned, &old, &new)
        })
        .await
        {
            Ok(warning) => warning,
            Err(error) => Some(crate::session::rename_transaction::rekey_warning(&error)),
        };
        if let Some(warning) = warning {
            tracing::warn!(target: "smart_rename", session = %id, "{warning}");
        }
    }
    drop(lifecycle);
    drop(title);
    drop(serialized);
    drop(namespace);
    state.runtime.publish(state).await?;
    outcome
}

pub(crate) async fn try_terminal_smart_rename(
    state: Arc<AppState>,
    profile: String,
    session_id: String,
    force: bool,
) {
    if let Err(error) = run_terminal_smart_rename(&state, &profile, &session_id, force, None).await
    {
        tracing::warn!(target: "smart_rename", session = %session_id, %error, "terminal title job failed");
    }
}

pub(crate) async fn run_terminal_smart_rename(
    state: &Arc<AppState>,
    profile: &str,
    session_id: &str,
    force: bool,
    mut basis: Option<RenameBasis>,
) -> Result<(), SmartRenameError> {
    use crate::session::smart_rename::TerminalRenameOutcome;

    let (reservation, title) = match compute_terminal_rename(profile, session_id, force).await? {
        TerminalRenameOutcome::Completed(reservation, title) => (reservation, title),
        TerminalRenameOutcome::Skipped if basis.is_some() => {
            return Err(skipped("Auto-name is not available for this session"));
        }
        TerminalRenameOutcome::AgentFailed(reason) if basis.is_some() => {
            return Err(SmartRenameError::Failed(reason));
        }
        TerminalRenameOutcome::Skipped | TerminalRenameOutcome::AgentFailed(_) => return Ok(()),
    };
    if let Some(guard) = &mut basis {
        let valid_title = title.is_some();
        let (storage, locks) = reservation.into_parts();
        guard.store = Some(storage);
        let result = apply_auto_title(state, session_id, profile, title, force, basis).await;
        drop(locks);
        result?;
        if valid_title {
            Ok(())
        } else {
            Err(SmartRenameError::Failed(
                "The agent's reply was not a usable title".into(),
            ))
        }
    } else {
        let result = apply_auto_title(state, session_id, profile, title, force, None).await;
        drop(reservation);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::smart_rename::MAX_CONCURRENT;

    async fn state_for_default_profile(rows: Vec<crate::session::Instance>) -> Arc<AppState> {
        let state = crate::server::test_support::build_test_app_state(rows);
        *state.canonical_metadata.write().await = crate::server::reload::CanonicalMetadata {
            default_profile: "default".into(),
            profiles: vec![crate::daemon::ProfileSnapshot {
                name: "default".into(),
                description: None,
                groups: Vec::new(),
                projects: Vec::new(),
            }],
            ..Default::default()
        };
        state
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn auto_title_publishes_its_complete_committed_profile() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut target = crate::session::Instance::new("Franks", "/tmp/title-target");
        target.source_profile = "default".into();
        let target_id = target.id.clone();
        storage
            .update(|rows, _| {
                rows.push(target.clone());
                Ok(())
            })
            .unwrap();
        let state = state_for_default_profile(vec![target]).await;
        state.runtime.publish(&state).await.unwrap();

        let peer = crate::session::Instance::new("Peer", "/tmp/title-peer");
        let peer_id = peer.id.clone();
        let mut group = crate::session::Group::new("Peer group", "peer");
        group.collapsed = true;
        storage
            .update(|rows, groups| {
                rows.push(peer);
                groups.push(group.clone());
                Ok(())
            })
            .unwrap();

        apply_auto_title(
            &state,
            &target_id,
            "default",
            Some("Commit canonical titles".into()),
            false,
            None,
        )
        .await
        .unwrap();

        let snapshot = state.runtime.snapshot(&state).await.unwrap();
        let titles: std::collections::BTreeMap<_, _> = snapshot
            .value
            .contents
            .sessions
            .iter()
            .map(|row| (row.id.as_str(), row.title.as_str()))
            .collect();
        assert_eq!(
            titles,
            std::collections::BTreeMap::from([
                (target_id.as_str(), "Commit canonical titles"),
                (peer_id.as_str(), "Peer"),
            ])
        );
        let profile = snapshot
            .value
            .contents
            .profiles
            .iter()
            .find(|profile| profile.name == "default")
            .unwrap();
        assert_eq!(profile.groups, vec![group]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn apply_auto_title_skips_duplicates_and_force_overwrites_manual_titles() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").expect("storage");
        let mut target = crate::session::Instance::new("Franks", "/tmp/shared/");
        target.source_profile = "default".to_string();
        let target_id = target.id.clone();
        let mut owner = crate::session::Instance::new("Already owned", "/tmp/shared");
        owner.source_profile = "default".to_string();
        let mut manual = crate::session::Instance::new("Britons", "/tmp/y");
        manual.source_profile = "default".to_string();
        manual.title = "Hand-picked".to_string();
        let manual_id = manual.id.clone();
        let rows = vec![target, owner, manual];
        storage
            .update(|instances, _groups| {
                *instances = rows.clone();
                Ok(())
            })
            .unwrap();
        let state = state_for_default_profile(rows).await;

        let error = apply_auto_title(
            &state,
            &target_id,
            "default",
            Some("Already owned".into()),
            false,
            None,
        )
        .await
        .expect_err("duplicate auto-title must report a skipped rename");
        assert!(matches!(error, SmartRenameError::Skipped(_)));
        let mut basis = RenameBasis::new("default".into(), "Franks".into(), false);
        basis.store = Some(crate::session::Storage::open_unwatched("default").unwrap());
        apply_auto_title(
            &state,
            &target_id,
            "default",
            Some("Franks".into()),
            true,
            Some(basis),
        )
        .await
        .unwrap();
        assert!(storage
            .load()
            .unwrap()
            .iter()
            .any(|row| row.id == target_id && row.smart_rename_attempted));
        apply_auto_title(
            &state,
            &manual_id,
            "default",
            Some("Regenerated title".into()),
            true,
            None,
        )
        .await
        .unwrap();

        let title_of = |instances: &[crate::session::Instance], id: &str| {
            instances
                .iter()
                .find(|instance| instance.id == id)
                .unwrap()
                .title
                .clone()
        };
        let persisted = storage.load().unwrap();
        let in_memory = state.instances.read().await.clone();
        for rows in [&persisted, &in_memory] {
            assert_eq!(title_of(rows, &target_id), "Franks");
            assert_eq!(title_of(rows, &manual_id), "Regenerated title");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn helper_title_result_cannot_commit_to_a_retargeted_store() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = crate::session::Instance::new("Franks", "/tmp/bound-profile");
        row.source_profile = "default".into();
        let id = row.id.clone();
        let mut basis = RenameBasis::new("default".into(), row.title.clone(), false);
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        basis.store = Some(crate::session::Storage::open_unwatched("default").unwrap());
        let path = storage.sessions_path();
        let replacement = path.with_file_name("replacement.json");
        let before = std::fs::read(path).unwrap();
        std::fs::rename(path, &replacement).unwrap();
        std::os::unix::fs::symlink(&replacement, path).unwrap();
        let state = state_for_default_profile(vec![row]).await;
        assert!(matches!(
            apply_auto_title(&state, &id, "default", Some("Must Not Land".into()), true, Some(basis)).await,
            Err(SmartRenameError::Failed(message)) if message.contains("profile storage binding changed")
        ));
        assert_eq!(std::fs::read(replacement).unwrap(), before);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_auto_title_commit_does_not_rekey_tmux() {
        use crate::tmux::test_helpers::{require_tmux, TmuxTestSession};

        require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = crate::session::Instance::new("Franks", "/tmp/write-failure");
        row.source_profile = "default".into();
        let id = row.id.clone();
        let old = crate::tmux::Session::generate_name(&id, &row.title);
        let new = crate::tmux::Session::generate_name(&id, "Must Not Land");
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let state = state_for_default_profile(vec![row]).await;
        let _old_session = TmuxTestSession::from_name(old.clone());
        let _new_session = TmuxTestSession::from_name(new.clone());
        let started = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &old, "sleep 60"])
            .status()
            .unwrap();
        assert!(started.success());

        let _failure = storage.fail_writes_for_test();
        assert!(matches!(
            apply_auto_title(
                &state,
                &id,
                "default",
                Some("Must Not Land".into()),
                false,
                None
            )
            .await,
            Err(SmartRenameError::Failed(message)) if message.contains("injected sessions write failure")
        ));
        assert_eq!(storage.load().unwrap()[0].title, "Franks");
        crate::tmux::refresh_session_cache();
        assert!(crate::tmux::Session::from_name(&old).exists());
        assert!(!crate::tmux::Session::from_name(&new).exists());
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn rename_deadline_covers_waiting_for_a_slot() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut inst = crate::session::Instance::new("Vikings", "/tmp/deadline-queue");
        inst.tool = "claude".to_string();
        inst.source_profile = "default".to_string();
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        // Both slots busy with other renames for longer than the deadline.
        let _held = state
            .smart_rename_semaphore
            .acquire_many(MAX_CONCURRENT as u32)
            .await
            .unwrap();

        let input = SmartRenameInput {
            first_user_prompt: "fix the login bug".to_string(),
            context: "fix the login bug".to_string(),
        };
        let started = tokio::time::Instant::now();
        assert_eq!(
            try_smart_rename(state.clone(), id, input, true).await,
            Err(SmartRenameError::TimedOut)
        );
        assert_eq!(started.elapsed(), RENAME_DEADLINE);
        assert!(state.smart_rename_inflight.lock().unwrap().is_empty());
    }

    #[test]
    fn is_duplicate_session_normalizes_trailing_slash() {
        // The skip in `apply_auto_title` / `apply_terminal_title` reuses the creation
        // predicate, which trims trailing '/' on both sides before comparing paths.
        let mut existing = crate::session::Instance::new("Already owned", "/tmp/shared");
        existing.source_profile = "default".to_string();
        let instances = [existing];
        let cases = [
            ("Already owned", "/tmp/shared", true),
            // "/tmp/shared/" and "/tmp/shared" are equal after trim_end_matches('/').
            ("Already owned", "/tmp/shared/", true),
            // trim_end_matches removes every trailing slash, not just one.
            ("Already owned", "/tmp/shared//", true),
            ("Already owned", "/tmp/other", false),
            // Same path, different title: not a duplicate.
            ("Different", "/tmp/shared", false),
        ];
        for (title, path, expected) in cases {
            assert_eq!(
                crate::session::is_duplicate_session(instances.iter(), title, path, None),
                expected,
                "title {title:?} path {path:?}"
            );
        }
    }

    #[test]
    fn should_trigger_smart_rename_only_on_clean_prompt_complete_stop() {
        use crate::acp::state::Event;
        let id = "s-1";
        let empty: HashSet<String> = HashSet::new();

        let clean = Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        assert!(should_trigger_smart_rename(&clean, id, &empty, &empty));

        for reason in [
            "rate_limited",
            "user_stopped",
            "user_forced",
            "agent_unresponsive",
            "prompt_orphaned",
            "reattach_idle",
            "approval_cancelled_on_restart",
            "restart_pending",
        ] {
            let ev = Event::Stopped {
                reason: reason.into(),
                initiator: None,
            };
            assert!(
                !should_trigger_smart_rename(&ev, id, &empty, &empty),
                "reason={reason} should not fire smart-rename"
            );
        }

        let non_stop = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "hi".into(),
            attachments: vec![],
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        assert!(!should_trigger_smart_rename(&non_stop, id, &empty, &empty));

        let mut attempted = HashSet::new();
        attempted.insert(id.to_string());
        assert!(
            !should_trigger_smart_rename(&clean, id, &attempted, &empty),
            "attempted-gate must short-circuit even for prompt_complete"
        );

        let mut inflight = HashSet::new();
        inflight.insert(id.to_string());
        assert!(
            !should_trigger_smart_rename(&clean, id, &empty, &inflight),
            "inflight-gate must short-circuit even for prompt_complete"
        );

        assert!(
            should_trigger_smart_rename(&clean, "other-session", &attempted, &empty),
            "gates must be per-session, not global"
        );
    }
}
