//! Apple containers an older AoE created run without their agent store
//! (`dropped_directory_mounts`),
//! so the only copy of the conversation is on the container's own disk. Only the user may
//! remove one: every other removal asks [`ensure_removable`] or [`ensure_replaceable`] first.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::HomeSeed;

use super::config::container_config::CONTAINER_HOME;
use crate::containers::container_interface::{InspectedContainer, VolumeMount};
use crate::containers::DockerContainer;

/// Bounds a script AoE runs in a container, so a wedged runtime cannot hold a launch.
const CONTAINER_SCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Why AoE left a sandbox container alone or did not start it, in words for the user. The
/// cause is in the log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SandboxRefusal(pub(crate) String);

pub(crate) struct UnmountedStore {
    store: VolumeMount,
    running: bool,
}

/// Runs `script` with `args` in the container.
pub(crate) fn run_container_script(
    container: &DockerContainer,
    script: &str,
    args: &[&str],
) -> Result<std::process::Output> {
    let script: Vec<String> = ["sh", "-c", script, "sh"]
        .iter()
        .chain(args)
        .map(|arg| (*arg).to_owned())
        .collect();
    let argv = container.build_exec_argv("", &script);
    let mut command = container.runtime().base.command();
    command.args(&argv[1..]).stdin(std::process::Stdio::null());
    crate::process::run_with_timeout(&mut command, CONTAINER_SCRIPT_TIMEOUT)?
        .context("the container runtime did not answer in time")
}

/// The store `container` was created with but runs without. A stopped container cannot be
/// asked, so its mounts alone decide. Always `None` on Docker and Podman.
pub(crate) fn find(container: &DockerContainer) -> Result<Option<UnmountedStore>> {
    if !container.runtime().file_mount_drops_directory() || !container.exists()? {
        return Ok(None);
    }
    let Some(inspected) = container.inspect()? else {
        return Ok(None);
    };
    let Some(found) = dropped_store(&inspected) else {
        return Ok(None);
    };
    if found.running {
        // A runtime with the bug fixed mounts it after all.
        let output = run_container_script(
            container,
            r#"while read -r _ _ _ _ path _; do if [ "$path" = "$1" ]; then echo mounted; fi; done < /proc/self/mountinfo && echo checked"#,
            &[&found.store.container_path],
        )?;
        let answer = String::from_utf8_lossy(&output.stdout);
        if answer.starts_with("mounted") {
            return Ok(None);
        }
        anyhow::ensure!(
            answer.trim() == "checked",
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    tracing::warn!(target: "containers.runtime", name = %container.name, store = %found.store.host_path,
        "the agent store is not mounted; conversations are only on the container's disk");
    Ok(Some(found))
}

/// The store Apple Container drops from these mounts, because a file in it is mounted too.
fn dropped_store(inspected: &InspectedContainer) -> Option<UnmountedStore> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home_files = [
        HomeSeed::ClaudeOnboarding,
        HomeSeed::GithubCredentialGitconfig,
    ]
    .map(|seed| format!("{CONTAINER_HOME}/{}", seed.file_name()));
    let folders: Vec<PathBuf> = inspected
        .bind_mounts
        .iter()
        .filter(|mount| home_files.contains(&mount.container_path))
        .filter_map(|file| Path::new(&file.host_path).parent().map(real))
        .collect();
    let store = inspected
        .bind_mounts
        .iter()
        .find(|mount| folders.contains(&real(Path::new(&mount.host_path))))?;
    Some(UnmountedStore {
        store: store.clone(),
        running: inspected.running,
    })
}

impl UnmountedStore {
    /// The folder the session's next container mounts as its store.
    fn destination(&self, session_id: &str) -> PathBuf {
        let mounted = Path::new(&self.store.host_path);
        if mounted.file_name().is_some_and(|name| name == "sandbox") {
            let own = mounted.with_file_name("sandbox-v2").join(session_id);
            if own.is_dir() {
                return own;
            }
        }
        mounted.to_path_buf()
    }

    fn copy_command(&self, name: &str, session_id: &str) -> String {
        let start = if self.running {
            String::new()
        } else {
            format!("container start {name} && ")
        };
        format!(
            "{start}container cp {name}:{}/projects {}",
            self.store.container_path,
            crate::session::environment::shell_escape(
                &self.destination(session_id).to_string_lossy()
            ),
        )
    }

    /// What to tell the user when a launch reuses the container.
    pub(crate) fn notice(&self, container: &DockerContainer, session_id: &str) -> String {
        format!(
            "This session's conversation is saved only inside its sandbox container, because Apple Container \
             did not connect the folder AoE keeps it in. Removing or recreating the container deletes the conversation. \
             To keep it, wait until the agent is idle and run the command below on your Mac while the container is \
             running (needs Apple Container 1.0.0 or newer). Then open this session's menu in the web dashboard and \
             choose More > Recreate container. The command: {}",
            self.copy_command(&container.name, session_id),
        )
    }

    fn refusal(&self, name: &str, session_id: &str) -> SandboxRefusal {
        let when = if self.running {
            "wait until the agent is idle, then run"
        } else {
            "run"
        };
        SandboxRefusal(format!(
            "AoE stopped here and deleted nothing. This needs a new sandbox container, but the session's conversation \
             is saved only inside the current one, because Apple Container did not connect the folder AoE keeps it in. \
             To keep the conversation, {when} this on your Mac (needs Apple Container 1.0.0 or newer): {} . Do not start \
             the session during the copy. When {}/projects holds the conversation's .jsonl files, open this session's \
             menu in the web dashboard, choose More > Recreate container, and try again. If you do not need the \
             conversation, choose Recreate container without the copy.",
            self.copy_command(name, session_id),
            self.destination(session_id).display(),
        ))
    }
}

/// Use the same inspection that proved the Apple guest was stopped, so Restore can distinguish
/// a confirmed only copy from an inspection failure.
pub(crate) fn stopped_worktree_store(
    inspected: &InspectedContainer,
    name: &str,
    session_id: &str,
) -> Option<SandboxRefusal> {
    debug_assert!(!inspected.running);
    dropped_store(inspected).map(|store| store.refusal(name, session_id))
}

/// Refuses to remove a container that holds, or may hold, the only copy of its conversation.
pub fn ensure_removable(
    container: &DockerContainer,
    session_id: &str,
) -> Result<(), SandboxRefusal> {
    match find(container) {
        Ok(None) => Ok(()),
        Ok(Some(found)) => Err(found.refusal(&container.name, session_id)),
        Err(error) => {
            log_unchecked(&container.name, &error);
            Err(SandboxRefusal(
                "AoE stopped here and deleted nothing. This needs a new sandbox container, but AoE could not check \
                 whether the session's conversation is also saved outside the current one. Check that Apple Container \
                 is installed and running, then try again. If you do not need the conversation, open this session's menu in the web \
                 dashboard and choose More > Recreate container."
                    .to_owned(),
            ))
        }
    }
}

/// [`ensure_removable`] for a session that may be archived, in the trash or deleted.
pub(crate) fn ensure_removable_by_hand(
    container: &DockerContainer,
    session_id: &str,
) -> Result<(), SandboxRefusal> {
    by_hand(find(container), &container.name, session_id, "")
}

/// [`ensure_removable`] for the stopped container a session pinned, on the runtime it pinned,
/// for an edit of a worktree that is no longer at `project_path`. The session cannot start
/// there, so the way out is by hand.
pub fn ensure_pinned_removable(
    pin: &super::SandboxPin,
    name: &str,
    session_id: &str,
    project_path: &str,
) -> Result<(), SandboxRefusal> {
    let find = || -> Result<Option<UnmountedStore>> {
        if !pin.runtime.runtime().file_mount_drops_directory()
            || !pin.runtime.container_exists(&pin.container_id)?
        {
            return Ok(None);
        }
        let inspected = pin.runtime.inspect_container(&pin.container_id)?;
        Ok(inspected.as_ref().and_then(dropped_store))
    };
    let first = format!(
        "move the worktree back to {project_path}, because the container cannot start without it. Then "
    );
    by_hand(find(), name, session_id, &first)
}

/// The refusal for a session that cannot use Recreate container; `first` comes before the copy.
fn by_hand(
    found: Result<Option<UnmountedStore>>,
    name: &str,
    session_id: &str,
    first: &str,
) -> Result<(), SandboxRefusal> {
    let delete = format!("container delete --force {name}");
    Err(SandboxRefusal(match found {
        Ok(None) => return Ok(()),
        Ok(Some(found)) => format!(
            "AoE stopped here and deleted nothing. This removes the session's old sandbox container, but the \
             conversation is saved only inside it, because Apple Container did not connect the folder AoE keeps it \
             in. To keep the conversation, {first}run this on your Mac (needs Apple Container 1.0.0 or newer): {} . \
             When {}/projects holds the conversation's .jsonl files, run `{delete}` and try again. If you do not need \
             the conversation, run only `{delete}` and try again.",
            found.copy_command(name, session_id),
            found.destination(session_id).display(),
        ),
        Err(error) => {
            log_unchecked(name, &error);
            format!(
                "AoE stopped here and deleted nothing. This removes the session's old sandbox container, but AoE \
                 could not check whether the conversation is also saved outside it. Check that Apple Container is \
                 installed and running, then try again. If you do not need the conversation, run `{delete}` and try again."
            )
        }
    }))
}

fn log_unchecked(name: &str, error: &anyhow::Error) {
    tracing::warn!(target: "containers.runtime", %name, error = %format_args!("{error:#}"),
        "could not check whether the agent store is mounted; keeping the container");
}

/// [`ensure_removable`] for a launch that must not go on in the old container. A kept one is
/// stopped, so no agent goes on in it with the mounts and credentials the launch replaces.
pub fn ensure_replaceable(
    container: &DockerContainer,
    session_id: &str,
) -> Result<(), SandboxRefusal> {
    let Err(refusal) = ensure_removable(container, session_id) else {
        return Ok(());
    };
    if matches!(container.is_running(), Ok(false)) || container.stop().is_err() {
        return Err(refusal);
    }
    // Worded for the stopped container.
    ensure_removable(container, session_id)
}
