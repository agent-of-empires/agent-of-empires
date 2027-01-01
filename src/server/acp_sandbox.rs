//! Sandbox container lifecycle for structured view sessions.

use crate::server::session_store::NativeSessionStore;
use crate::session::conversation_carry::ForkCopyRefusal;
use crate::session::{BeforeStartHook, Instance, Releasing, SessionStore};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) struct LaunchExclusion {
    state: Arc<crate::server::AppState>,
    namespace: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    instance: Option<tokio::sync::OwnedMutexGuard<()>>,
    submission: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// Set while the guards are given up for a hook run: whether the launch held the
    /// submission guard, which [`Self::reacquire`] takes back.
    released: Option<bool>,
    /// Ends every wait for the guards, see [`Self::acquire_cancellable`].
    cancelled: CancellationToken,
}

impl LaunchExclusion {
    pub(crate) async fn acquire(
        state: Arc<crate::server::AppState>,
        id: &str,
        submission: bool,
    ) -> Result<Self> {
        let namespace = state.profile_namespace.clone().read_owned().await;
        let submission = if submission {
            Some(
                state
                    .session_service
                    .prompt_submission_for_session(id)
                    .await
                    .ok_or(crate::session::SessionGone)?,
            )
        } else {
            None
        };
        let instance = state.instance_lock(id).await.lock_owned().await;
        Ok(Self {
            state,
            namespace: Some(namespace),
            instance: Some(instance),
            submission,
            released: None,
            cancelled: CancellationToken::new(),
        })
    }

    /// Take all launch guards for maintenance that can defer a busy session.
    pub(crate) async fn try_acquire(state: Arc<crate::server::AppState>, id: &str) -> Option<Self> {
        let namespace = state.profile_namespace.clone().try_read_owned().ok()?;
        let submission = state.session_service.try_prompt_submission(id).await?;
        let instance = state.instance_lock(id).await.try_lock_owned().ok()?;
        Some(Self {
            state,
            namespace: Some(namespace),
            instance: Some(instance),
            submission: Some(submission),
            released: None,
            cancelled: CancellationToken::new(),
        })
    }

    /// [`Self::acquire`] for a launch that already holds its lease. A purge keeps the guards
    /// until that lease is gone, so `cancelled` ends this wait and the one after a hook.
    /// `None` when it did.
    pub(crate) async fn acquire_cancellable(
        state: Arc<crate::server::AppState>,
        id: &str,
        submission: bool,
        cancelled: &CancellationToken,
    ) -> Option<Result<Self>> {
        let acquired = cancelled
            .run_until_cancelled(Self::acquire(state, id, submission))
            .await?;
        Some(acquired.map(|exclusion| Self {
            cancelled: cancelled.clone(),
            ..exclusion
        }))
    }

    /// Gives the guards up for a hook run, which holds the session's resolution slot. It
    /// never waits for them while it holds the slot: they are taken back by
    /// [`Self::reacquire`] once the slot is free, so every caller takes the guards first and
    /// the slot second.
    fn release_for_hook(&mut self) {
        let submission = self.submission.is_some();
        self.released.get_or_insert(submission);
        self.instance.take();
        self.submission.take();
        self.namespace.take();
    }

    /// Takes back what [`Self::release_for_hook`] gave up, then re-validates the launch: the
    /// session may have been deleted, trashed or restarted while the guards were out. Does
    /// nothing when the guards were not released.
    fn reacquire(&mut self, instance: &Instance, store: &NativeSessionStore) -> Result<()> {
        let Some(submission) = self.released else {
            return Ok(());
        };
        let acquired = tokio::runtime::Handle::current().block_on(Self::acquire_cancellable(
            self.state.clone(),
            &instance.id,
            submission,
            &self.cancelled,
        ));
        *self = acquired.context("the launch was cancelled during its hook")??;
        validate_launch(store, instance)
    }

    pub(crate) fn take_submission(&mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.submission.take()
    }

    pub(crate) async fn prepare_native_establishment(
        &self,
        supervisor: &crate::acp::supervisor::Supervisor<crate::acp::supervisor::ChannelSink>,
        admission: &mut crate::acp::supervisor::LaunchAdmission,
        reservation: &mut crate::acp::supervisor::ResumeReservation,
    ) -> std::result::Result<Instance, crate::acp::supervisor::SupervisorError> {
        supervisor
            .prepare_launch_admission(admission, reservation, self.namespace.as_ref())
            .await
    }

    /// The before-start hook of a launch under this exclusion: it mints with the guards
    /// released and takes them back after the session's slot is released.
    fn before_start_hook<'a>(
        &'a mut self,
        store: &'a NativeSessionStore,
    ) -> impl BeforeStartHook + 'a {
        Releasing::new(
            self,
            |exclusion: &mut &mut Self,
             instance: &mut Instance,
             config: &crate::session::LaunchConfig| {
                exclusion.release_for_hook();
                instance.mint_before_start_env(config)
            },
            move |exclusion: &mut &mut Self, instance: &mut Instance| {
                exclusion.reacquire(instance, store)
            },
        )
    }
}

/// The published text of a launch error: its chain, without a pull's runtime output or the
/// source lines a config parse error quotes.
pub(crate) fn launch_error_text(error: &anyhow::Error) -> String {
    use crate::containers::error::DockerError;
    if let Some(refused) = error.downcast_ref::<crate::session::LaunchSettingsRefused>() {
        return refused.to_string();
    }
    if let Some(refused) = error.downcast_ref::<ForkCopyRefusal>() {
        return refused.to_string();
    }
    let mut parts = Vec::new();
    for cause in error.chain() {
        if cause.is::<toml::de::Error>() {
            break;
        }
        if let Some(DockerError::ImagePullFailed { runtime, image, .. }) = cause.downcast_ref() {
            parts.push(format!("{runtime} couldn't pull image {image}"));
            break;
        }
        parts.push(cause.to_string());
    }
    parts.join(": ")
}

/// [`launch_error_text`] after `step`, unless it already says what became of the Session.
pub(crate) fn launch_failure_text(step: &str, error: &anyhow::Error) -> String {
    let text = launch_error_text(error);
    if error.is::<crate::session::LaunchSettingsRefused>() || error.is::<ForkCopyRefusal>() {
        text
    } else {
        format!("{step}: {text}")
    }
}

/// Sandbox login admission for a start that brings its own agent and `provider_env`, without
/// bringing anything up. A `before_start` hook runs with the launch locks released, and the
/// session is checked again once they are back.
pub(crate) async fn admit_sandbox_launch(
    store: Arc<NativeSessionStore>,
    mut instance: Instance,
    mut exclusion: LaunchExclusion,
    launch_agent: Option<String>,
    request_env: Vec<(String, String)>,
) -> Result<LaunchExclusion> {
    tokio::task::spawn_blocking(move || {
        validate_launch(&*store, &instance)?;
        if instance.is_sandboxed() {
            instance.ensure_sandbox_launchable_for(
                &*store,
                launch_agent.as_deref(),
                &request_env,
                &mut exclusion.before_start_hook(&store),
            )?;
        }
        Ok(exclusion)
    })
    .await
    .context("sandbox login admission task failed to join")?
}

/// Admits a launch that stops the running agent first: a refusal leaves the worker and
/// container as they are. `launched` is the row as that launch reads it, `current` the stored
/// one. A `before_start` hook the answer waits for runs after every other check, with
/// `exclusion` released; the launch that follows takes its result.
pub(crate) fn admit_relaunch(
    store: &NativeSessionStore,
    current: &mut Instance,
    launched: &Instance,
    exclusion: Option<&mut LaunchExclusion>,
) -> Result<()> {
    if !launched.preflight_relaunch(store, false)? {
        return Ok(());
    }
    validate_launch(store, current)?;
    match exclusion {
        Some(exclusion) => {
            current.resolve_due_before_start(store, &mut exclusion.before_start_hook(store))?
        }
        None => current.resolve_due_before_start(store, &mut Instance::mint_before_start_env)?,
    }
    // Still waiting when another launch took the result: this launch then runs the hook again.
    launched.preflight_relaunch(store, false).map(|_| ())
}

pub(crate) async fn ensure_container_for_session(
    store: Arc<NativeSessionStore>,
    instance: Instance,
    exclusion: LaunchExclusion,
) -> Result<(Option<crate::session::SandboxInfo>, LaunchExclusion)> {
    ensure_container_for_session_with_request_env(store, instance, exclusion, None, Vec::new())
        .await
}

/// [`ensure_container_for_session`] for a launch that carries a request's `provider_env` and
/// the agent the request selected. The sandbox login admission counts a credential the
/// request supplies for this launch, as the launch forwards it, and reads the allowlist of
/// `launch_agent`'s adapter, the one the launch forwards host variables by (`None` is the
/// stored agent). Both live in memory for the check only: they are neither stored nor
/// logged, and a later launch without the request is admitted on what is stored.
pub(crate) async fn ensure_container_for_session_with_request_env(
    store: Arc<NativeSessionStore>,
    instance: Instance,
    exclusion: LaunchExclusion,
    launch_agent: Option<String>,
    request_env: Vec<(String, String)>,
) -> Result<(Option<crate::session::SandboxInfo>, LaunchExclusion)> {
    ensure_container_holding_exclusion(store, instance, exclusion, launch_agent, request_env)
        .await
        .map_err(|(error, _)| error)
}

/// [`ensure_container_for_session_with_request_env`], whose failure keeps the exclusion so the
/// caller can publish it before another launch starts. `None` when the task panicked.
pub(crate) async fn ensure_container_holding_exclusion(
    store: Arc<NativeSessionStore>,
    mut instance: Instance,
    mut exclusion: LaunchExclusion,
    launch_agent: Option<String>,
    request_env: Vec<(String, String)>,
) -> std::result::Result<
    (Option<crate::session::SandboxInfo>, LaunchExclusion),
    (anyhow::Error, Option<LaunchExclusion>),
> {
    let ensured = tokio::task::spawn_blocking(move || {
        let ensured = ensure_container_blocking(
            &store,
            &mut instance,
            &mut exclusion,
            launch_agent.as_deref(),
            &request_env,
        );
        (ensured, exclusion)
    })
    .await
    .context("docker ensure task failed to join");
    match ensured {
        Ok((Ok(sandbox), exclusion)) => Ok((sandbox, exclusion)),
        Ok((Err(error), exclusion)) => Err((error, Some(exclusion))),
        Err(error) => Err((error, None)),
    }
}

fn ensure_container_blocking(
    store: &Arc<NativeSessionStore>,
    instance: &mut Instance,
    exclusion: &mut LaunchExclusion,
    launch_agent: Option<&str>,
    request_env: &[(String, String)],
) -> Result<Option<crate::session::SandboxInfo>> {
    validate_launch(&**store, instance)?;
    if !instance.is_sandboxed() {
        return Ok(None);
    }
    instance.ensure_sandbox_launchable_for(
        &**store,
        launch_agent,
        request_env,
        &mut exclusion.before_start_hook(store),
    )?;
    let provider_swap = instance
        .sandbox_info
        .as_ref()
        .is_some_and(|sandbox| sandbox.provider != instance.agent_provider);
    instance.ensure_workspace_mount_is_project(&**store, provider_swap)?;
    instance.replace_container_of_another_provider();
    let (container, created) = instance
        .ensure_container_with_hook_in(
            &**store,
            &tokio_util::sync::CancellationToken::new(),
            None,
            exclusion.before_start_hook(store),
        )
        .context("ensuring sandbox container")?;
    publish_built_sandbox(store, instance, &container, created)?;
    Ok(instance.sandbox_info.clone())
}

fn validate_launch(store: &dyn SessionStore, expected: &Instance) -> Result<()> {
    let row = store
        .load()?
        .into_iter()
        .find(|row| row.id == expected.id)
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    let binding = crate::acp::state::NativeBindingState::capture(expected);
    let binding_matches = if expected.terminal_destination_preflight && row.terminal_rebind_pending
    {
        let mut destination = row.clone();
        destination.rebind_for_terminal_launch()?;
        binding.matches(&destination)
    } else {
        binding.matches(&row)
    };
    anyhow::ensure!(
        store.storage().profile() == expected.source_profile
            && row.lifecycle_generation == expected.lifecycle_generation
            && row.title == expected.title
            && row.agent_provider == expected.agent_provider
            && row.is_structured()
            && binding_matches
            && row.acp_establishment == expected.acp_establishment
            && row.launch_is_finalized(),
        crate::session::LifecycleReservationError::Superseded
    );
    row.ensure_startable()?;
    Ok(())
}

fn publish_built_sandbox(
    store: &NativeSessionStore,
    instance: &Instance,
    container: &crate::containers::DockerContainer,
    created: bool,
) -> Result<()> {
    if let Err(error) = record_built_sandbox(store, instance) {
        if created
            && !error.is::<crate::session::SessionCommitApplied>()
            && (error.is::<crate::session::LifecycleReservationError>()
                || error.is::<crate::session::SessionGone>())
        {
            let id = instance
                .sandbox_info
                .as_ref()
                .and_then(|sandbox| sandbox.container_id.as_deref())
                .expect("successful construction records its container ID");
            if let Err(cleanup) = container.remove_created(id) {
                anyhow::bail!("Sandbox construction was superseded: {error:#}; created container {id} requires cleanup: {cleanup}");
            }
        }
        return Err(error);
    }
    Ok(())
}

fn record_built_sandbox(store: &NativeSessionStore, instance: &Instance) -> Result<()> {
    let _lifecycle = store
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    validate_launch(store, instance)?;
    store.commit_metadata(&mut |rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == instance.id)
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            row.lifecycle_generation == instance.lifecycle_generation
                && row.title == instance.title
                && row.agent_provider == instance.agent_provider,
            crate::session::LifecycleReservationError::Superseded
        );
        row.sandbox_info = instance.sandbox_info.clone();
        row.sandbox_pin = instance.sandbox_pin.clone();
        Ok(())
    })?;
    store
        .adopt_runtime_fields(instance)
        .context(crate::session::SessionCommitApplied)
}

/// A fake `docker` on `PATH` whose containers are directories, for sandbox construction tests.
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    pub(crate) struct ConstructionHookCleanup(pub(crate) String);

    impl Drop for ConstructionHookCleanup {
        fn drop(&mut self) {
            crate::hooks::cleanup_hook_status_dir(&self.0);
        }
    }

    pub(crate) fn construction_runtime(
    ) -> (tempfile::TempDir, crate::session::test_support::EnvGuard) {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.path().join("resources")).unwrap();
        std::fs::write(root.path().join("next-id"), "built-original").unwrap();
        // IDs own resource directories. Names are mutable attributes, not deletion keys.
        // Both ID and name lookup work, so name-based cleanup would remove a replacement.
        let script = r#"#!/bin/sh
set -eu
root=@ROOT@
find_resource() {
    if [ -d "$root/resources/$1" ]; then
        resource="$root/resources/$1"
        return 0
    fi
    for candidate in "$root"/resources/*; do
        [ -d "$candidate" ] || continue
        if [ "$(cat "$candidate/name")" = "$1" ]; then
            resource="$candidate"
            return 0
        fi
    done
    echo "Error: No such container: $1" >&2
    return 1
}
case "$1" in
    --version|info) exit 0 ;;
    image) [ "$2" = inspect ]; exit 0 ;;
    volume) [ "$2" = ls ]; exit 0 ;;
    exec) exit 1 ;;
    run)
        shift
        name= workdir= generation= agent= fingerprint= mounts=
        unset shared
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --name) name=$2; shift 2 ;;
                -w) workdir=$2; shift 2 ;;
                -v)
                    case "$2" in
                        /*:*)
                            target=${2#*:}
                            mounts="$mounts${mounts:+,}{\"Type\":\"bind\",\"Source\":\"${2%%:*}\",\"Destination\":\"${target%%:*}\",\"RW\":true}" ;;
                    esac
                    shift 2 ;;
                --label)
                    case "$2" in
                        com.agent-of-empires.sandbox-store-generation=*) generation=${2#*=} ;;
                        com.agent-of-empires.agent-tool=*) agent=${2#*=} ;;
                        com.agent-of-empires.mount-fingerprint=*) fingerprint=${2#*=} ;;
                        com.agent-of-empires.workspace-root=*) wsroot=${2#*=} ;;
                        com.agent-of-empires.shared-credential-mounts=*) shared=${2#*=} ;;
                    esac
                    shift 2 ;;
                *) shift ;;
            esac
        done
        [ -n "$name" ]
        if find_resource "$name" 2>/dev/null; then
            echo 'name already in use' >&2
            exit 1
        fi
        id=$(cat "$root/next-id")
        resource="$root/resources/$id"
        mkdir "$resource"
        printf '%s' "$name" > "$resource/name"
        printf '%s' "$workdir" > "$resource/workdir"
        printf '%s' "$generation" > "$resource/generation"
        printf '%s' "$agent" > "$resource/agent"
        printf '%s' "$fingerprint" > "$resource/fingerprint"
        if [ -n "${shared+x}" ]; then printf '%s' "$shared" > "$resource/shared"; fi
        if [ -n "${wsroot+x}" ]; then printf '%s' "$wsroot" > "$resource/root"; fi
        printf '[%s]' "$mounts" > "$resource/mounts"
        printf '%s' true > "$resource/running"
        printf '%s\n' "$id"
        ;;
    container)
        [ "$2" = inspect ]
        for target do :; done
        find_resource "$target" || exit 1
        id=${resource##*/}
        if [ "$#" -eq 3 ]; then
            mounts=$(cat "$resource/mounts" 2>/dev/null || echo '[]')
            running=$(cat "$resource/running")
            printf '[{"Id":"%s","State":{"Running":%s},"Mounts":%s}]\n' "$id" "$running" "$mounts"
        else
            case "$4" in
                '{{.Id}}') printf '%s\n' "$id" ;;
                '{{.State.Running}}') cat "$resource/running" ;;
                '{{.Config.WorkingDir}}') cat "$resource/workdir" ;;
                *sandbox-store-generation*) cat "$resource/generation" ;;
                *agent-tool*) cat "$resource/agent" ;;
                *mount-fingerprint*) cat "$resource/fingerprint" ;;
                *shared-credential-mounts*) cat "$resource/shared" 2>/dev/null || true ;;
                '{{json .Config.Labels}}')
                    labels=
                    if [ -e "$resource/root" ]; then
                        labels=$(printf '"com.agent-of-empires.workspace-root":"%s"' "$(cat "$resource/root")")
                    fi
                    if [ -e "$resource/shared" ]; then
                        labels="$labels${labels:+,}$(printf '"com.agent-of-empires.shared-credential-mounts":"%s"' "$(cat "$resource/shared")")"
                    fi
                    printf '{%s}\n' "$labels" ;;
                *) echo 'unsupported inspect format' >&2; exit 64 ;;
            esac
        fi
        ;;
    start)
        find_resource "$2" || exit 1
        printf '%s' true > "$resource/running"
        ;;
    rm)
        for target do :; done
        find_resource "$target" || exit 1
        if [ -e "$root/deny-remove" ]; then
            echo 'fixture removal refused' >&2
            exit 1
        fi
        rm -r "$resource"
        ;;
    *) echo 'unsupported runtime command' >&2; exit 64 ;;
esac
"#
        .replace(
            "@ROOT@",
            &crate::session::environment::shell_escape(&root.path().to_string_lossy()),
        );
        let docker = bin.join("docker");
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = crate::session::test_support::path_prepended(&bin);
        (root, path)
    }
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    use super::test_support::{construction_runtime, ConstructionHookCleanup};
    use super::*;
    use crate::session::SandboxInfo;
    use std::sync::atomic::Ordering;

    #[test]
    fn a_config_parse_error_is_published_without_its_source_line() {
        let parsed = toml::from_str::<toml::Table>("token = hunter2");
        let error = parsed
            .context("Failed to parse config.toml")
            .context("ensuring sandbox container")
            .unwrap_err();
        assert_eq!(
            launch_error_text(&error),
            "ensuring sandbox container: Failed to parse config.toml"
        );
    }

    fn sandboxed(built_for: Option<&str>) -> Instance {
        let mut instance = Instance::new("claude", "/tmp/aoe-provider-stamp");
        instance.source_profile = "default".into();
        instance.runtime = crate::session::View::Structured;
        instance.agent_provider = Some("vertex".into());
        instance.sandbox_info = Some(SandboxInfo {
            provider: built_for.map(str::to_owned),
            enabled: true,
            container_id: Some("old-container".into()),
            image: "alpine:latest".into(),
            container_name: "aoe-sandbox-stamp".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: Some("/old-workdir".into()),
            workspace_root_identity: None,
        });
        instance
    }

    async fn native(
        instance: &Instance,
    ) -> (Arc<crate::server::AppState>, Arc<NativeSessionStore>) {
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (store, ()) = NativeSessionStore::open_for_launch(state.clone(), instance, ())
            .await
            .unwrap();
        (state, store)
    }

    #[cfg(unix)]
    fn construction_instance(project: &std::path::Path) -> Instance {
        let mut instance = sandboxed(None);
        instance.project_path = project.to_string_lossy().into_owned();
        instance.tool = "bash".into();
        instance.agent_provider = None;
        instance.sandbox_store_generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
        let sandbox = instance.sandbox_info.as_mut().unwrap();
        sandbox.container_id = None;
        sandbox.container_name = crate::containers::DockerContainer::generate_name(&instance.id);
        sandbox.container_workdir = None;
        instance
    }

    #[cfg(unix)]
    async fn construct_for_test(
        store: Arc<NativeSessionStore>,
        mut instance: Instance,
    ) -> (Instance, crate::containers::DockerContainer, bool) {
        tokio::task::spawn_blocking(move || -> Result<_> {
            let (container, created) = instance.ensure_container_with_hook_in(
                &*store,
                &tokio_util::sync::CancellationToken::new(),
                None,
                Instance::mint_before_start_env,
            )?;
            Ok((instance, container, created))
        })
        .await
        .unwrap()
        .unwrap()
    }

    #[cfg(unix)]
    fn seed_running_resource(root: &std::path::Path, id: &str, name: &str) {
        let resource = root.join("resources").join(id);
        std::fs::create_dir(&resource).unwrap();
        let generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION.to_string();
        for (field, value) in [
            ("name", name),
            ("workdir", "/workspace/project"),
            ("generation", generation.as_str()),
            ("agent", ""),
            ("fingerprint", ""),
            ("running", "true"),
        ] {
            std::fs::write(resource.join(field), value).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn reusing_a_container_replaces_a_stale_stored_id() {
        use crate::session::DirectoryIdentity;
        let stale = DirectoryIdentity { dev: 1, ino: 2 };
        let labelled = DirectoryIdentity { dev: 7, ino: 42 };
        // Adoption takes the identity from the container's own label: a labelled
        // container restores it, an unlabelled one clears the stored value.
        for (label, expected) in [(Some("7:42"), Some(labelled)), (None, None)] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let sandbox = instance.sandbox_info.as_mut().unwrap();
            sandbox.container_id = Some("replaced-long-ago".into());
            sandbox.workspace_root_identity = Some(stale);
            let name = sandbox.container_name.clone();
            seed_running_resource(runtime.path(), "live-id", &name);
            let root = runtime.path().join("resources/live-id/root");
            match label {
                Some(label) => std::fs::write(root, label).unwrap(),
                None => std::fs::remove_file(root).unwrap_or(()),
            }
            let (_state, store) = native(&instance).await;
            let (built, _container, created) = construct_for_test(store, instance).await;
            assert!(!created);
            let sandbox = built.sandbox_info.unwrap();
            assert_eq!(sandbox.container_id.as_deref(), Some("live-id"));
            assert_eq!(sandbox.workspace_root_identity, expected, "{label:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_present_root_label_is_validated_even_when_empty() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let (_built, container, _created) = construct_for_test(store, instance).await;
        let root = runtime.path().join("resources/built-original/root");

        std::fs::remove_file(&root).unwrap_or(());
        assert_eq!(
            container.workspace_root_identity("built-original").unwrap(),
            None
        );
        std::fs::write(&root, "7:42").unwrap();
        assert!(container
            .workspace_root_identity("built-original")
            .unwrap()
            .is_some());
        for invalid in ["", "junk"] {
            std::fs::write(&root, invalid).unwrap();
            assert!(
                container.workspace_root_identity("built-original").is_err(),
                "{invalid:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn an_overridden_workspace_mount_is_refused_by_path_before_anything_runs() {
        let _app = crate::session::test_support::isolate_app_dir();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let set_volumes = |volumes: Vec<String>| {
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.extra_volumes = volumes;
            })
            .unwrap();
        };
        let preflight = |instance: Instance, store: Arc<NativeSessionStore>, replacing: bool| async move {
            tokio::task::spawn_blocking(move || {
                instance.ensure_workspace_mount_is_project(&*store, replacing)
            })
            .await
            .unwrap()
        };

        set_volumes(Vec::new());
        preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap();

        // The override's source does not exist: the conflict is still named.
        set_volumes(vec!["/nonexistent/elsewhere:/workspace/project".into()]);
        let error = preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            std::fs::read_dir(runtime.path().join("resources"))
                .unwrap()
                .next()
                .is_none(),
            "the preflight creates nothing"
        );

        // An existing container keeps its own bind when reused, but a planned
        // replacement is judged on the config that would replace it.
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        seed_running_resource(runtime.path(), "old", &name);
        preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap();
        let error = preflight(instance.clone(), store.clone(), true)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        // A container built for another tool is replaced by the launch.
        std::fs::write(runtime.path().join("resources/old/agent"), "another-tool").unwrap();
        let error = preflight(instance, store, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            runtime.path().join("resources").join("old").exists(),
            "the refused replacement leaves the old container"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_reused_container_is_judged_at_its_live_workdir_not_a_stale_pin() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.sandbox_info.as_mut().unwrap().container_workdir = Some("/stale".into());
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        seed_running_resource(runtime.path(), "old", &name);
        let resource = runtime.path().join("resources/old");
        std::fs::write(resource.join("workdir"), "/live").unwrap();
        let bind = |source: &str, target: &str| {
            format!(r#"{{"Type":"bind","Source":"{source}","Destination":"{target}","RW":true}}"#)
        };
        std::fs::write(
            resource.join("mounts"),
            format!(
                "[{},{}]",
                bind(&project.to_string_lossy(), "/live"),
                bind("/nonexistent/elsewhere", "/stale")
            ),
        )
        .unwrap();
        let (_state, store) = native(&instance).await;
        tokio::task::spawn_blocking(move || {
            instance.ensure_workspace_mount_is_project(&*store, false)
        })
        .await
        .unwrap()
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_shared_credential_replacement_is_checked_before_the_container_is_removed() {
        let app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            config.sandbox.extra_volumes = vec!["/nonexistent/elsewhere:/workspace/project".into()];
        })
        .unwrap();
        let claude = app.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
        )
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.tool = "claude".into();
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        // Built before its agent shared a credential file: the label is empty.
        seed_running_resource(runtime.path(), "old", &name);
        std::fs::write(runtime.path().join("resources/old/running"), "false").unwrap();
        let (_state, store) = native(&instance).await;

        let structured_store = store.clone();
        let mut structured = instance.clone();
        let error = tokio::task::spawn_blocking(move || {
            structured.ensure_container_with_hook_in(
                &*structured_store,
                &tokio_util::sync::CancellationToken::new(),
                None,
                Instance::mint_before_start_env,
            )
        })
        .await
        .unwrap()
        .err()
        .expect("the Structured launch is refused")
        .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            runtime.path().join("resources/old").exists(),
            "the refused replacement leaves the old container"
        );

        let mut terminal = instance;
        terminal.runtime = crate::session::View::Terminal;
        let (_built, _container, created) = construct_for_test(store, terminal).await;
        assert!(created, "a Terminal launch still replaces it");
        assert!(!runtime.path().join("resources/old").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_fork_that_cannot_copy_keeps_the_container_it_would_replace() {
        const PARENT: &str = "11111111-2222-3333-4444-555555555555";
        let app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let transcript = format!("projects/real/{PARENT}.jsonl");
        // (the source has the conversation, the launch starts fresh, the container is replaced)
        for (readable, fresh, replaced) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
        ] {
            let source = app.path().join(format!("source-{readable}"));
            if readable {
                let file = source.join(&transcript);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "said\n").unwrap();
            }
            let mut fork = construction_instance(&project);
            fork.tool = "claude".into();
            fork.fork_pending = Some(PARENT.into());
            fork.fork_source_store = Some(source);
            let home = dirs::home_dir().unwrap();
            let child = crate::session::config::container_config::sandbox_store_dir(
                "claude", &home, None, &fork.id,
            );
            let child = child.unwrap().unwrap();
            let _hooks = ConstructionHookCleanup(fork.id.clone());
            let next_id = |id: String| std::fs::write(runtime.path().join("next-id"), id).unwrap();
            let id = fork.id.clone();
            next_id(format!("old-{id}"));
            let (state, store) = native(&fork).await;
            // A first come-up, which leaves the copy to the agent's start.
            let (mut fork, _, created) = construct_for_test(store.clone(), fork).await;
            assert!(created && !child.join("projects").exists());
            let old = runtime.path().join(format!("resources/old-{id}"));
            std::fs::write(old.join("agent"), "another-tool").unwrap();
            next_id(format!("new-{id}"));
            fork.launches_fresh = fresh;
            let exclusion = LaunchExclusion::acquire(state, &id, false).await.unwrap();
            let launched = ensure_container_for_session(store, fork, exclusion).await;

            let case = format!("readable={readable} fresh={fresh}");
            let refusal = launched
                .err()
                .map(|error| launch_failure_text("step", &error));
            assert_eq!(refusal.is_none(), replaced, "{case}: {refusal:?}");
            if let Some(refusal) = refusal {
                assert!(refusal.starts_with("This fork didn't start"), "{refusal}");
            }
            assert_eq!(old.exists(), !replaced, "{case}");
            let copied = std::fs::read_to_string(child.join(&transcript)).ok();
            assert_eq!(copied.as_deref(), readable.then_some("said\n"), "{case}");
            let rows = crate::session::Storage::new_unwatched("default")
                .unwrap()
                .load();
            let row = rows.unwrap().remove(0);
            assert_eq!(row.fork_pending.as_deref(), Some(PARENT), "{case}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_stopped_containers_old_bind_is_judged_where_it_is_reused() {
        let app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let claude = app.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
        )
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.tool = "claude".into();
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        // Stopped, with an old bind that mounts the workspace from elsewhere.
        seed_running_resource(runtime.path(), "old", &name);
        let resource = runtime.path().join("resources/old");
        std::fs::write(resource.join("running"), "false").unwrap();
        let mounts = serde_json::json!([
            {"Type": "bind", "Source": "/nonexistent/elsewhere",
             "Destination": "/workspace/project", "RW": true},
            {"Type": "bind", "Source": claude.join("sandbox-v2/.credentials.json"),
             "Destination": "/root/.claude/.credentials.json", "RW": true},
        ]);
        std::fs::write(resource.join("mounts"), mounts.to_string()).unwrap();
        let (_state, store) = native(&instance).await;
        let launch = |mut instance: Instance, store: Arc<NativeSessionStore>| async move {
            tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap()
        };
        let preflight = |instance: Instance, store: Arc<NativeSessionStore>| async move {
            tokio::task::spawn_blocking(move || {
                instance.ensure_workspace_mount_is_project(&*store, false)
            })
            .await
            .unwrap()
        };

        // Same credential label: the container is reused, so its old bind is refused
        // before it starts.
        std::fs::write(resource.join("shared"), "/root/.claude/.credentials.json").unwrap();
        let error = launch(instance.clone(), store.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        // The launch finished the pending store move; nothing else replaces it now.
        preflight(instance.clone(), store.clone()).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(resource.join("running")).unwrap(),
            "false",
            "the refused reuse never starts the container"
        );

        // A credential mismatch replaces it, so the corrected planned mount decides.
        std::fs::write(resource.join("shared"), "").unwrap();
        preflight(instance.clone(), store.clone()).await.unwrap();
        assert!(launch(instance, store).await.unwrap());
        assert!(!resource.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_stopped_container_is_reused_only_with_the_credential_bind_the_launch_selects() {
        use std::os::unix::fs::PermissionsExt;

        let app = crate::session::test_support::isolate_app_dir();
        let claude = app.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        let login = crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2);
        std::fs::write(claude.join(".credentials.json"), &login).unwrap();
        let (runtime, _path) = construction_runtime();
        // `security` misses, so no test reads the Keychain.
        let security = runtime.path().join("bin/security");
        std::fs::write(&security, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.tool = "claude".into();
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let managed = claude.join("sandbox-v2");
        let private = managed.join(&instance.id).join(".credentials.json");
        let private_login = crate::session::sandbox_login::claude::fixtures::credential(1);
        let shared = managed.join(".credentials.json");
        let lock = shared.with_extension("lock");
        let resource = runtime.path().join("resources/built-original");
        let running = resource.join("running");
        let mut placed_on_create = false;
        const RESTORE_MANAGED_STEP: usize = 11;
        // Reuse compares the explicit source even without a managed file.
        for (step, (explicit, creates)) in [
            (Some("explicit.json"), true),
            (Some("explicit.json"), false),
            (Some("other.json"), true),
            (Some("other.json"), false),
            (Some("explicit.json"), true),
            (None, true), // Explicit bind removed while managed sync is blocked.
            (None, false),
            (Some("explicit.json"), true),
            (None, true),  // Legacy unlabeled guest with an old explicit bind.
            (None, false), // Its replacement has no credential file bind and is reused.
            (Some("explicit.json"), true),
            (None, true), // Managed sync restored; switch directly back to managed.
            (None, false),
        ]
        .into_iter()
        .enumerate()
        {
            match step {
                1 => {
                    std::fs::remove_file(&shared).unwrap();
                    std::fs::remove_file(&lock).unwrap();
                    // Fail managed sync without relying on permissions or privileges.
                    std::fs::create_dir(&lock).unwrap();
                }
                3 => std::fs::create_dir(&shared).unwrap(),
                8 => {
                    // The older builder's container has the bind from the preceding
                    // launch, but no label. It cannot be reused under an empty plan.
                    std::fs::remove_file(resource.join("shared")).unwrap();
                }
                RESTORE_MANAGED_STEP => {
                    std::fs::remove_dir(&shared).unwrap();
                    std::fs::remove_dir(&lock).unwrap();
                }
                _ => {}
            }
            let extra_volumes = explicit
                .map(|name| {
                    let source = managed.join(name);
                    std::fs::create_dir_all(&managed).unwrap();
                    std::fs::write(&source, &login).unwrap();
                    format!("{}:/root/.claude/.credentials.json", source.display())
                })
                .into_iter()
                .collect::<Vec<_>>();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.extra_volumes = extra_volumes;
            })
            .unwrap();
            if step > 0 {
                std::fs::write(&running, "false").unwrap();
            }
            let (launched, _, created) = construct_for_test(store.clone(), instance).await;
            instance = launched;
            assert_eq!(created, creates, "step {step}");
            let destination = "/root/.claude/.credentials.json";
            let selected = explicit
                .map(|name| managed.join(name))
                .or_else(|| (step >= RESTORE_MANAGED_STEP).then(|| shared.clone()));
            let label = resource.join("shared");
            let mounts: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(resource.join("mounts")).unwrap())
                    .unwrap();
            let bind = mounts
                .as_array()
                .unwrap()
                .iter()
                .find(|mount| mount["Destination"] == destination);
            if let Some(selected) = selected {
                assert_eq!(
                    std::fs::read_to_string(label).unwrap(),
                    destination,
                    "step {step}"
                );
                assert_eq!(
                    bind.and_then(|mount| mount["Source"].as_str()),
                    Some(selected.to_str().unwrap()),
                    "step {step}: {mounts}"
                );
            } else {
                assert!(!label.exists(), "step {step}: unexpected credential label");
                assert!(bind.is_none(), "step {step}: {mounts}");
            }
            if let Some(name) = explicit {
                assert_eq!(std::fs::read_to_string(managed.join(name)).unwrap(), login);
            }
            if step == 0 {
                placed_on_create = private.is_file();
                std::fs::write(&private, &private_login).unwrap();
            } else {
                if step < RESTORE_MANAGED_STEP {
                    assert_eq!(
                        std::fs::read_to_string(&private).unwrap(),
                        private_login,
                        "step {step}"
                    );
                }
                assert_eq!(
                    shared.is_file(),
                    step >= RESTORE_MANAGED_STEP,
                    "step {step}"
                );
                assert_eq!(shared.exists(), step >= 3, "step {step}");
            }
        }
        assert!(placed_on_create);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_launch_refuses_a_conflicting_mount_before_it_removes_or_creates() {
        for case in ["none", "another-tool", "stale-generation"] {
            for structured in [true, false] {
                let _app = crate::session::test_support::isolate_app_dir();
                crate::session::config::update_config(|config| {
                    config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                    config.sandbox.extra_volumes =
                        vec!["/nonexistent/elsewhere:/workspace/project".into()];
                })
                .unwrap();
                let (runtime, _path) = construction_runtime();
                let project = runtime.path().join("project");
                std::fs::create_dir(&project).unwrap();
                let mut instance = construction_instance(&project);
                let _hooks = ConstructionHookCleanup(instance.id.clone());
                let name = instance
                    .sandbox_info
                    .as_ref()
                    .unwrap()
                    .container_name
                    .clone();
                let old = runtime.path().join("resources/old");
                if case != "none" {
                    seed_running_resource(runtime.path(), "old", &name);
                    std::fs::write(old.join("running"), "false").unwrap();
                    match case {
                        "another-tool" => std::fs::write(old.join("agent"), "another-tool"),
                        _ => std::fs::write(old.join("generation"), "1"),
                    }
                    .unwrap();
                }
                let (_state, store) = native(&instance).await;
                if !structured {
                    instance.runtime = crate::session::View::Terminal;
                }
                let result = tokio::task::spawn_blocking(move || {
                    instance
                        .ensure_container_with_hook_in(
                            &*store,
                            &tokio_util::sync::CancellationToken::new(),
                            None,
                            Instance::mint_before_start_env,
                        )
                        .map(|(_, created)| created)
                })
                .await
                .unwrap();
                let label = format!("{case} structured={structured}");
                if structured {
                    let error = result.expect_err(&label).to_string();
                    assert!(error.contains("extra_volumes"), "{label}: {error}");
                    assert_eq!(old.exists(), case != "none", "{label}");
                    let created = std::fs::read_dir(runtime.path().join("resources"))
                        .unwrap()
                        .count();
                    assert_eq!(created, usize::from(case != "none"), "{label}");
                } else {
                    assert!(result.expect(&label), "{label}");
                    assert!(!old.exists(), "{label}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_pending_store_move_does_not_reap_a_container_a_structured_launch_refuses() {
        for structured in [true, false] {
            let app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.extra_volumes =
                    vec!["/nonexistent/elsewhere:/workspace/project".into()];
            })
            .unwrap();
            let claude = app.path().join(".claude");
            std::fs::create_dir_all(&claude).unwrap();
            std::fs::write(
                claude.join(".credentials.json"),
                crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
            )
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            // The claude tool's fresh state counts as a pending store move.
            instance.tool = "claude".into();
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            assert!(instance.sandbox_store_move_pending());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", &name);
            let old = runtime.path().join("resources/old");
            std::fs::write(old.join("running"), "false").unwrap();
            let (_state, store) = native(&instance).await;
            if !structured {
                instance.runtime = crate::session::View::Terminal;
            }
            let probe = instance.clone();
            let result = tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap();
            // The migration is what reaps a container, and it ends the pending state.
            assert_eq!(probe.sandbox_store_move_pending(), structured);
            if structured {
                let error = result.expect_err("refused").to_string();
                assert!(error.contains("extra_volumes"), "{error}");
                assert!(old.exists(), "the refused launch keeps the container");
            } else {
                assert!(result.unwrap());
                assert!(!old.exists());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_launch_checks_a_running_containers_bind_before_reusing_it() {
        // (structured, bind is the project, accepted)
        for (structured, compatible, accepted) in [
            (true, false, false),
            (true, true, true),
            (false, false, true),
        ] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", &name);
            let source = if compatible {
                project.to_string_lossy().into_owned()
            } else {
                "/nonexistent/elsewhere".into()
            };
            std::fs::write(
                runtime.path().join("resources/old/mounts"),
                format!(
                    r#"[{{"Type":"bind","Source":"{source}","Destination":"/workspace/project","RW":true}}]"#
                ),
            )
            .unwrap();
            let (_state, store) = native(&instance).await;
            if !structured {
                instance.runtime = crate::session::View::Terminal;
            }
            let result = tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap();
            let label = format!("structured={structured} compatible={compatible}");
            if accepted {
                assert!(!result.expect(&label), "{label}: reused, not created");
            } else {
                let error = result.expect_err(&label).to_string();
                assert!(error.contains("extra_volumes"), "{label}: {error}");
            }
            assert!(runtime.path().join("resources/old").exists(), "{label}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn unpublished_sandbox_cleanup_preserves_resource_ownership() {
        for case in ["created", "reused", "replacement", "gone", "cleanup-fails"] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "unrelated", "another-session");
            if case == "reused" {
                seed_running_resource(runtime.path(), "built-original", &name);
            }
            let (state, store) = native(&instance).await;
            let (built, container, created) = construct_for_test(store.clone(), instance).await;
            assert_eq!(created, case != "reused", "{case}");
            let id = built
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref()
                .unwrap();
            assert_eq!(id, "built-original", "{case}");
            let original = runtime.path().join("resources").join(id);
            assert!(
                original.is_dir(),
                "{case}: factory must create or reuse a live resource"
            );
            if matches!(case, "replacement" | "cleanup-fails") {
                std::fs::write(original.join("name"), format!("{name}-detached")).unwrap();
                seed_running_resource(runtime.path(), "same-name-replacement", &name);
            }
            if case == "cleanup-fails" {
                std::fs::write(runtime.path().join("deny-remove"), "").unwrap();
            }
            let superseded = store.clone();
            tokio::task::spawn_blocking(move || {
                superseded.commit(&mut |rows, _| {
                    if case == "gone" {
                        rows.clear();
                    } else {
                        rows[0].lifecycle_generation += 1;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap()
            .unwrap();
            let disk_before = std::fs::read(store.storage().sessions_path()).unwrap();
            let canonical_before = serde_json::to_value(&*state.instances.read().await).unwrap();
            let error = tokio::task::spawn_blocking(move || {
                publish_built_sandbox(&store, &built, &container, created)
            })
            .await
            .unwrap()
            .unwrap_err();
            if case == "cleanup-fails" {
                assert!(format!("{error:#}").contains("built-original"));
            } else {
                assert!(
                    error.is::<crate::session::LifecycleReservationError>()
                        || error.is::<crate::session::SessionGone>(),
                    "{case}: {error:#}"
                );
            }
            assert_eq!(
                original.is_dir(),
                matches!(case, "reused" | "cleanup-fails"),
                "{case}"
            );
            assert!(
                runtime.path().join("resources/unrelated").is_dir(),
                "{case}"
            );
            if matches!(case, "replacement" | "cleanup-fails") {
                let replacement = runtime.path().join("resources/same-name-replacement");
                assert!(replacement.is_dir(), "{case}");
                assert_eq!(
                    std::fs::read_to_string(replacement.join("name")).unwrap(),
                    name
                );
            }
            let disk = crate::session::Storage::open_unwatched("default").unwrap();
            assert_eq!(
                std::fs::read(disk.sessions_path()).unwrap(),
                disk_before,
                "{case}"
            );
            assert_eq!(
                serde_json::to_value(&*state.instances.read().await).unwrap(),
                canonical_before,
                "{case}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn committed_sandbox_survives_canonical_adoption_failure() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (state, store) = native(&instance).await;
        let (built, container, created) = construct_for_test(store.clone(), instance).await;
        assert!(created);
        let failing_state = state.clone();
        let error = tokio::task::spawn_blocking(move || {
            crate::server::session_store::before_next_adoption_for_test(move || {
                failing_state
                    .canonical_metadata
                    .blocking_write()
                    .profiles
                    .clear();
            });
            publish_built_sandbox(&store, &built, &container, created)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            error.is::<crate::session::SessionCommitApplied>(),
            "{error:#}"
        );
        assert!(runtime.path().join("resources/built-original").is_dir());
        let disk = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref(),
            Some("built-original")
        );
        assert!(state.instances.read().await[0]
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_id
            .is_none());
        assert!(matches!(
            *state.canonical_health.read().await,
            crate::daemon::RuntimeHealth::Degraded { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn unpublished_sandbox_does_not_cross_a_replaced_physical_profile() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (state, store) = native(&instance).await;
        let (built, container, created) = construct_for_test(store.clone(), instance).await;
        assert!(created);
        let profile = store
            .storage()
            .sessions_path()
            .parent()
            .unwrap()
            .to_path_buf();
        let detached = profile.with_file_name("detached-default");
        std::fs::rename(&profile, &detached).unwrap();
        let replacement = crate::session::Storage::new_unwatched("default").unwrap();
        replacement
            .update(|rows, _| {
                rows.push(Instance::new("replacement profile", "/tmp/replacement"));
                Ok(())
            })
            .unwrap();
        let replacement_before = std::fs::read(replacement.sessions_path()).unwrap();
        let detached_before = std::fs::read(detached.join("sessions.json")).unwrap();
        let error = tokio::task::spawn_blocking(move || {
            publish_built_sandbox(&store, &built, &container, created)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            !error.is::<crate::session::SessionCommitApplied>(),
            "{error:#}"
        );
        assert!(runtime.path().join("resources/built-original").is_dir());
        assert_eq!(
            std::fs::read(replacement.sessions_path()).unwrap(),
            replacement_before
        );
        assert_eq!(
            std::fs::read(detached.join("sessions.json")).unwrap(),
            detached_before
        );
        assert!(state.instances.read().await[0]
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_id
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_rebuild_invalidates_snapshots_read_before_it() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let old = sandboxed(None);
        let (state, store) = native(&old).await;
        let epoch = state.mutation_epoch.load(Ordering::SeqCst);
        let mut rebuilt = old.clone();
        let sandbox = rebuilt.sandbox_info.as_mut().unwrap();
        sandbox.provider = Some("vertex".into());
        sandbox.container_id = Some("new-container".into());
        sandbox.container_workdir = Some("/new-workdir".into());
        tokio::task::spawn_blocking(move || record_built_sandbox(&store, &rebuilt))
            .await
            .unwrap()
            .unwrap();
        crate::server::test_support::reload_disk_snapshot_at_epoch_for_test(
            &state,
            vec![old],
            epoch,
        )
        .await;
        let rows = state.instances.read().await;
        let sandbox = rows[0].sandbox_info.as_ref().unwrap();
        assert_eq!(sandbox.provider.as_deref(), Some("vertex"));
        assert_eq!(sandbox.container_id.as_deref(), Some("new-container"));
        assert_eq!(sandbox.container_workdir.as_deref(), Some("/new-workdir"));
        let disk = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref(),
            Some("new-container")
        );
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_workdir
                .as_deref(),
            Some("/new-workdir")
        );
    }

    /// A provider switch stores its provider with the container it replaces, never before.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_provider_switch_is_recorded_with_its_container() {
        use crate::server::test_support::load_instances_from_disk_for_test as load;
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.agent_provider = Some("vertex".into());
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        seed_running_resource(runtime.path(), "live-id", &name);
        let refuse = runtime.path().join("deny-remove");
        std::fs::write(&refuse, "").unwrap();
        let (state, store) = native(&instance).await;
        // The first launch cannot remove the container; the last finds its own.
        for (built, live) in [
            (None, "live-id"),
            (Some("vertex"), "built-original"),
            (Some("vertex"), "built-original"),
        ] {
            let row = load("default").remove(0);
            let exclusion = LaunchExclusion::acquire(state.clone(), &row.id, true)
                .await
                .unwrap();
            let launched = ensure_container_for_session(store.clone(), row, exclusion).await;
            assert_eq!(launched.is_ok(), built.is_some(), "{:?}", launched.err());
            let stored = load("default").remove(0).sandbox_info.unwrap();
            assert_eq!(stored.provider.as_deref(), built);
            let resources = std::fs::read_dir(runtime.path().join("resources")).unwrap();
            let names: Vec<_> = resources.map(|entry| entry.unwrap().file_name()).collect();
            assert_eq!(names, [live]);
            // A second replacement would reuse no id.
            std::fs::write(
                runtime.path().join("next-id"),
                if built.is_some() {
                    "built-again"
                } else {
                    "built-original"
                },
            )
            .unwrap();
            _ = std::fs::remove_file(&refuse);
        }
    }

    /// Two overlapping admissions of one session, through the real launch guards (profile
    /// namespace, prompt submission, instance lock). The first runs a healthy hook with its
    /// guards released; the second takes them and waits for the first's resolution. When
    /// the hook finishes, the first must get its guards back without waiting on the second,
    /// which is waiting on the first's slot: both are admitted, on one hook run, with no
    /// wait for the slot to time out. Synchronized by two FIFOs (the hook is up, the hook
    /// may finish) and the slot's waiter count, never by sleeping. The test holds both
    /// FIFOs open read-write and nonblocking, so no thread can block on a missing peer
    /// and every wait is bounded by a deadline.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn overlapping_admissions_run_one_hook_without_a_lock_order_cycle() {
        let app_dir = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ])
        .and_set("SHELL", "/bin/sh");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let project = app_dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (counter, up, go) = (
            app_dir.path().join("hook-runs"),
            app_dir.path().join("hook-up"),
            app_dir.path().join("hook-go"),
        );
        for fifo in [&up, &go] {
            assert!(std::process::Command::new("mkfifo")
                .arg(fifo)
                .status()
                .unwrap()
                .success());
        }
        // Read-write keeps each FIFO open without a peer: the hook's open never blocks and
        // written bytes persist until read.
        let open_fifo = |path: &std::path::Path| {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .unwrap()
        };
        let (mut up_fifo, mut go_fifo) = (open_fifo(&up), open_fifo(&go));
        let quoted = |path: &std::path::Path| {
            crate::session::environment::shell_escape(&path.to_string_lossy())
        };
        let hook = format!(
            "echo run >> {}; echo up > {}; read go < {}; echo ANTHROPIC_API_KEY=sk-hook",
            quoted(&counter),
            quoted(&up),
            quoted(&go),
        );
        crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook]).unwrap();
        let mut instance = sandboxed(None);
        instance.project_path = project.to_string_lossy().into_owned();
        instance.tool = "claude".into();
        instance.agent_name = Some("claude".into());
        instance.agent_provider = None;
        let id = instance.id.clone();
        let (state, store) = native(&instance).await;

        // A bound for a failing run: a wait for the slot gives up after the hook deadline
        // plus a margin, which would otherwise be the production two minutes.
        let admit = |exclusion: LaunchExclusion| {
            let (store, mut instance) = (store.clone(), instance.clone());
            tokio::task::spawn_blocking(move || {
                let _deadline =
                    crate::session::HookTimeoutScope::new(std::time::Duration::from_secs(10));
                let mut exclusion = exclusion;
                let launched = instance.clone();
                admit_relaunch(&store, &mut instance, &launched, Some(&mut exclusion))
                    .map(|()| exclusion)
            })
        };

        let first = LaunchExclusion::acquire(state.clone(), &id, true)
            .await
            .unwrap();
        let first = admit(first);
        // The hook is running: the first admission released its guards for it.
        let up_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut signal = [0u8; 8];
        loop {
            match std::io::Read::read(&mut up_fifo, &mut signal) {
                Ok(n) if n > 0 => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("reading the hook signal: {e}"),
            }
            if first.is_finished() {
                panic!(
                    "the first admission ended before the hook signalled: {:?}",
                    first.await.unwrap().map(|_| ())
                );
            }
            assert!(
                std::time::Instant::now() < up_deadline,
                "the first admission never ran the hook"
            );
            tokio::task::yield_now().await;
        }
        let second = LaunchExclusion::acquire(state.clone(), &id, true)
            .await
            .unwrap();
        let second = admit(second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::session::before_start_slot_waiters(&id) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the second admission never waited for the slot"
            );
            tokio::task::yield_now().await;
        }
        std::io::Write::write_all(&mut go_fifo, b"go\n").unwrap();

        // The second finishes on the first's resolution; its guards go back before the
        // first (which may be queued for them) is awaited.
        let second = second.await.unwrap();
        let second_ok = second.is_ok();
        let second_error = second.as_ref().err().map(|e| format!("{e:#}"));
        drop(second);
        let first = first.await.unwrap();
        assert!(first.is_ok(), "first admission: {:?}", first.err());
        assert!(second_ok, "second admission: {second_error:?}");
        drop(first);
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap().lines().count(),
            1,
            "one hook run between the two admissions"
        );
    }
}
