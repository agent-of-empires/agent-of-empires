//! Shared session restart logic.
//!
//! Restarting a session re-runs the start cascade. For sandboxed sessions that
//! shells out to Docker (image pull with no built-in timeout, container
//! create/start) and runs the `before_start` host hook, any of which can block
//! for seconds. The daemon runs it off the caller's thread; the TUI submits
//! it as a runtime mutation.

use crate::session::{Instance, OldContainer, StartOutcome};

pub struct RestartRequest {
    pub session_id: String,
    /// The instance to restart. `perform_restart` mutates it through the start
    /// cascade and hands the post-cascade snapshot back in `RestartResult`.
    pub instance: Instance,
    pub size: Option<(u16, u16)>,
    /// Skip on_launch hooks that already ran in the background creation poller.
    pub skip_on_launch: bool,
    /// Kill a hook that outlives the recovery hook timeout, so a hung hook
    /// cannot wedge the worker. Unset for the launch behind Enter or a new
    /// session, whose hooks have always run unbounded.
    pub bound_hooks: bool,
    pub old_container: OldContainer,
    /// Copy the conversation into the incoming account's agent config root.
    /// Set on a swap that changes only the account (#4030); planned against the
    /// pre-swap row and run inside the cascade, once the outgoing agent is dead
    /// and before the incoming one starts.
    pub conversation_carry: Option<crate::session::conversation_carry::ConversationCarry>,
}

pub struct RestartResult {
    pub session_id: String,
    /// Pre-cascade snapshot used as a compare-and-swap baseline when merging
    /// peer-writable identity fields back into a live row.
    pub before: Box<Instance>,
    /// Post-cascade instance snapshot. Written back into the TUI's in-memory
    /// copy so `#[serde(skip)]` fields (e.g. `last_start_time`) and the
    /// cascade's mutations (cleared stale `agent_session_id`, container id)
    /// survive without a disk reload.
    pub instance: Box<Instance>,
    pub outcome: Result<StartOutcome, String>,
}

pub fn perform_restart(request: RestartRequest) -> RestartResult {
    let RestartRequest {
        session_id,
        mut instance,
        size,
        skip_on_launch,
        bound_hooks,
        old_container,
        conversation_carry,
    } = request;

    let before = instance.clone();

    // Recovery bounds hooks so a hanging command cannot wedge its worker.
    let outcome = {
        let _scope = bound_hooks.then(|| {
            crate::session::recovery::HookTimeoutScope::new(
                crate::session::recovery::recovery_hook_timeout(),
            )
        });
        instance
            .restart_replacing_sandbox_container(
                size,
                skip_on_launch,
                old_container,
                conversation_carry,
            )
            .map_err(|e| e.to_string())
    };

    RestartResult {
        session_id,
        before: Box::new(before),
        instance: Box::new(instance),
        outcome,
    }
}

#[cfg(all(test, unix))]
pub(super) mod tests {
    use super::*;
    use crate::session::test_support::{path_prepended, EnvGuard};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// One stopped guest at the usual name, with an ID distinct from that name.
    /// Nothing can be created, so the restart control won't reach pane creation.
    pub(in crate::session) fn stopped_restart_guest(
        root: &Path,
        name: &str,
        id: &str,
    ) -> (EnvGuard, PathBuf, PathBuf) {
        let bin = root.join("runtime-bin");
        std::fs::create_dir(&bin).unwrap();
        let docker = bin.join("docker");
        let calls = bin.join("calls");
        let guest = bin.join("guest");
        std::fs::write(&calls, "").unwrap();
        std::fs::write(&guest, format!("{name} {id}\n")).unwrap();
        std::fs::write(
            &docker,
            r#"#!/bin/sh
set -eu
[ "$1" != --version ] || { echo 'Docker version 27.0.0'; exit 0; }
cd "${0%/*}"
printf '%s\n' "$*" >> calls
case "$1" in ps) exit 0 ;; esac
for target do :; done
case "$*" in
    'container inspect '*|rm\ *)
        if ! [ -f guest ] || ! read -r name id < guest ||
            { [ "$target" != "$name" ] && [ "$target" != "$id" ]; }; then
            echo "No such container: $target" >&2
            exit 1
        fi
        case "$*" in
            'container inspect -f {{.Id}} '*) printf '%s\n' "$id"; exit 0 ;;
            'container inspect -f {{.State.Running}} '*) echo false; exit 0 ;;
            'container inspect -f '*) ;; # Other formatted probes are not modeled.
            'container inspect '*)
                printf '[{"Id":"%s","State":{"Running":false},"Mounts":[]}]\n' "$id"
                exit 0 ;;
            rm\ *) [ "$target" != "$id" ] || exec /bin/rm guest ;;
        esac ;;
esac
echo 'permission denied' >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = path_prepended(&bin)
            .and_set(
                "DOCKER_HOST",
                format!("unix://{}", root.join(".docker/run/docker.sock").display()),
            )
            .and_set("DOCKER_CONFIG", root.join(".docker"))
            .and_unset(&["DOCKER_CONTEXT"]);
        // Invoke by absolute path so an unexecutable fixture cannot fall through to PATH.
        assert!(std::process::Command::new(&docker)
            .arg("--version")
            .output()
            .unwrap()
            .status
            .success());
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        (env, calls, guest)
    }

    /// A tool-swap restart must not remove a container whose session a peer
    /// lifecycle operation still owns (#3972).
    #[test]
    #[serial_test::serial]
    fn tool_swap_restart_removes_container_only_after_owning_launch_reservation() {
        use crate::session::{LifecycleOperation, LifecycleReservation, SandboxInfo};

        let profile = "restart-discard-reservation";
        for peer_reserved in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let mut instance = Instance::new("Test Session", temp.path().to_str().unwrap());
            let name = crate::containers::DockerContainer::generate_name(&instance.id);
            let id = "tool-swap-predecessor-id";
            let (_runtime, calls, guest) = stopped_restart_guest(temp.path(), &name, id);
            let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
            instance.source_profile = profile.to_string();
            instance.tool = "codex".to_string();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: Some(id.to_owned()),
                image: "ubuntu:latest".to_string(),
                container_name: name,
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            if peer_reserved {
                instance.lifecycle_generation = 1;
                instance.lifecycle_reservation = Some(LifecycleReservation {
                    op: LifecycleOperation::Launch,
                    generation: 1,
                    at: crate::time::Timestamp::now(),
                    owner: None,
                });
            }
            storage
                .update(|instances, _groups| {
                    instances.push(instance.clone());
                    Ok(())
                })
                .unwrap();

            let result = perform_restart(RestartRequest {
                session_id: instance.id.clone(),
                instance,
                size: None,
                skip_on_launch: false,
                bound_hooks: true,
                old_container: OldContainer::Discard,
                conversation_carry: None,
            });

            let error = result
                .outcome
                .expect_err("the fake runtime fails every launch");
            assert_eq!(error.contains("busy"), peer_reserved, "{error}");
            let calls = std::fs::read_to_string(calls).unwrap();
            let removal_targets: Vec<_> = calls
                .lines()
                .filter(|line| line.starts_with("rm "))
                .map(|line| line.split_whitespace().last().unwrap())
                .collect();
            let expected: &[&str] = if peer_reserved { &[] } else { &[id] };
            assert_eq!(
                removal_targets.as_slice(),
                expected,
                "peer_reserved={peer_reserved}: {error}"
            );
            assert_eq!(guest.exists(), peer_reserved);
        }
    }
}
