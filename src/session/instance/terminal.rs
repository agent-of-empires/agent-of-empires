//! Companion terminal panes, on the host and inside a container.

use super::*;

/// Command run inside the sandbox container for the web Container terminal tab.
///
/// Resolves the container user's preferred shell at spawn time, inside the
/// container. Known-compatible shells run in login mode so profile/rc files
/// load; other authorized shells run plain.
/// Resolution order: the passwd entry, `$SHELL`, bash, then sh. Each candidate
/// is resolved and validated inside the container as a regular executable
/// authorized shell. Passwd is read directly when `getent` is unavailable.
///
/// The script is evaluated by the container's `/bin/sh`, not the host shell tmux
/// uses to spawn the session, so the embedded `$()` runs in the container. The
/// host does not propagate its own `$SHELL` into the container, so this reads the
/// container's value, not the host's.
///
/// `@KNOWN_SHELLS@` and `@LOGIN_FLAG_SHELLS@` are substituted from
/// [`crate::session::environment`] so the container tab recognizes the same
/// shells, and makes the same login-mode call, as the host tab.
const CONTAINER_TERMINAL_AUTODETECT_SCRIPT: &str = r#"passwd_file=$1
shells_file=$2

lookup_shell() {
    wanted_uid=$1
    while IFS=: read -r _ _ entry_uid _ _ _ candidate || [ -n "$candidate" ]; do
        if [ "$entry_uid" = "$wanted_uid" ]; then
            printf "%s\n" "$candidate"
            return
        fi
    done
}

resolve_shell() {
    candidate=$1
    case "$candidate" in
        ""|-*) return 1 ;;
    esac

    case "$candidate" in
        */*) resolved=$candidate ;;
        *) resolved=$(command -v "$candidate" 2>/dev/null) || return 1 ;;
    esac
    case "$resolved" in
        /*) ;;
        */*)
            directory=${resolved%/*}
            filename=${resolved##*/}
            directory=$(CDPATH= cd "$directory" 2>/dev/null && pwd -P) || return 1
            resolved=$directory/$filename
            ;;
        *) return 1 ;;
    esac
    [ -f "$resolved" ] && [ -x "$resolved" ] || return 1

    case "${resolved##*/}" in
        @KNOWN_SHELLS@)
            printf "%s\n" "$resolved"
            return
            ;;
    esac

    if [ -r "$shells_file" ]; then
        while IFS= read -r allowed || [ -n "$allowed" ]; do
            case "$allowed" in
                ""|\#*) continue ;;
            esac
            if [ "$resolved" = "$allowed" ]; then
                printf "%s\n" "$resolved"
                return
            fi
        done < "$shells_file"
    fi
    return 1
}

uid=$(id -u 2>/dev/null || true)
if [ -z "$uid" ] && [ -r /proc/self/status ]; then
    while read -r key _ effective _; do
        if [ "$key" = "Uid:" ]; then
            uid=$effective
            break
        fi
    done < /proc/self/status
fi

passwd_shell=
if [ -n "$uid" ]; then
    if command -v getent >/dev/null 2>&1; then
        passwd_shell=$(getent passwd "$uid" 2>/dev/null | lookup_shell "$uid")
    fi
    if [ -z "$passwd_shell" ] && [ -r "$passwd_file" ]; then
        passwd_shell=$(lookup_shell "$uid" < "$passwd_file")
    fi
fi

shell=$(resolve_shell "$passwd_shell" || resolve_shell "${SHELL-}" || resolve_shell bash || resolve_shell /bin/sh) || {
    printf "%s\n" "No usable shell found in container" >&2
    exit 127
}
export SHELL=$shell
case "${shell##*/}" in
    @LOGIN_FLAG_SHELLS@) exec "$shell" -l ;;
    *) exec "$shell" ;;
esac
"#;

fn container_terminal_autodetect_command(passwd_file: &str, shells_file: &str) -> String {
    let script = CONTAINER_TERMINAL_AUTODETECT_SCRIPT
        .replace(
            "@KNOWN_SHELLS@",
            &crate::session::environment::known_shell_case_pattern(),
        )
        .replace(
            "@LOGIN_FLAG_SHELLS@",
            &crate::session::environment::login_flag_shell_case_pattern(),
        );
    format!(
        "/bin/sh -c {} aoe-container-terminal {} {}",
        shell_escape_script_word(&script),
        shell_escape_script_word(passwd_file),
        shell_escape_script_word(shells_file)
    )
}

fn container_terminal_exec_options(workdir: &str, env_args: &str) -> String {
    format!("-w {} {}", shell_escape_script_word(workdir), env_args)
}

#[derive(Debug, thiserror::Error)]
#[error("Tool '{0}' requires a configured non-empty foreground command")]
pub struct ToolLaunchUnavailable(pub String);

/// Answer to a request that may use a pane but not start one.
#[derive(Debug, thiserror::Error)]
#[error("The program in this pane has ended; nothing was started")]
pub struct PaneNotRunning;

/// Why a click may not have this pane. A tmux that did not answer is no proof that it ended.
fn refuse_start(session_name: &str) -> anyhow::Error {
    if crate::tmux::utils::pane_ended(session_name) {
        PaneNotRunning.into()
    } else {
        anyhow::anyhow!("tmux did not answer")
    }
}

impl Instance {
    pub fn acquire_auxiliary_locks_in(
        &mut self,
        store: &dyn crate::session::SessionStore,
    ) -> Result<(crate::session::StorageFlock, crate::session::StorageFlock)> {
        let title = crate::session::storage::acquire_session_title_lock(&self.id)?;
        let lifecycle = store.storage().acquire_instance_lifecycle_lock(&self.id)?;
        store.check_available()?;
        match self.reconcile_from_store(store) {
            Ok(()) => {}
            // A row missing from the store and a generation this row no longer
            // owns are one error here; only the first is a session that is
            // gone, so it must not answer as a busy lifecycle. The extra read
            // runs on the refusal path alone. #4116.
            Err(error)
                if error.downcast_ref::<LifecycleReservationError>()
                    == Some(&LifecycleReservationError::Superseded) =>
            {
                if store.load()?.iter().all(|row| row.id != self.id) {
                    return Err(crate::session::SessionGone.into());
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        self.ensure_startable()?;
        self.check_auxiliary_lifecycle()?;
        Ok((title, lifecycle))
    }

    /// Refuse a transition while holding the current row's title and lifecycle locks.
    pub fn check_auxiliary_lifecycle(&self) -> Result<()> {
        anyhow::ensure!(
            !matches!(self.status, Status::Creating | Status::Deleting),
            LifecycleReservationError::Superseded
        );
        if self.has_fresh_lifecycle_reservation(Timestamp::now()) {
            return Err(LifecycleReservationError::Busy(
                self.lifecycle_reservation
                    .as_ref()
                    .expect("fresh reservation")
                    .op,
            )
            .into());
        }
        Ok(())
    }

    pub fn start_tool_with_size_in(
        &mut self,
        tool_name: &str,
        size: Option<(u16, u16)>,
        store: &dyn crate::session::SessionStore,
        adoption: Option<&crate::session::LegacyToolAdoption>,
        legacy_scope: Option<&crate::tmux::LegacyToolScope>,
        only_if_running: bool,
    ) -> Result<(tmux::ToolSession, bool)> {
        let (_title, _lifecycle) = self.acquire_auxiliary_locks_in(store)?;
        let config = store.configuration(Some(store.storage().profile()))?;
        let tool = config
            .tools
            .get(tool_name)
            .filter(|tool| !tool.command.is_empty() && !tool.background)
            .ok_or_else(|| ToolLaunchUnavailable(tool_name.to_owned()))?;
        if let Some(adoption) = adoption {
            anyhow::ensure!(
                adoption.profile == self.source_profile
                    && adoption.lifecycle_generation == self.lifecycle_generation,
                LifecycleReservationError::Superseded
            );
        }
        // Settling a stop left unfinished would end the pane.
        anyhow::ensure!(
            !only_if_running
                || adoption.is_some()
                || !tmux::ToolSession::has_pending_retirement(&self.id, tool_name)?,
            PaneNotRunning
        );
        let retired = tmux::ToolSession::settle_pending_retirement(&self.id, tool_name, adoption)?;
        let panes = crate::tmux::batch_pane_metadata()?;
        let session = if let Some(adoption) = adoption.filter(|_| !retired) {
            let scope = legacy_scope.ok_or(crate::tmux::LegacyToolUnavailable(
                "complete catalogue unavailable",
            ))?;
            tmux::ToolSession::adopt_legacy_snapshot(
                &self.id,
                &self.title,
                tool_name,
                &self.source_profile,
                adoption,
                &panes,
                scope,
            )?
            .0
        } else {
            tmux::ToolSession::from_snapshot(&self.id, &self.title, tool_name, &panes)
                .map_err(|error| error.context(ToolLaunchUnavailable(tool_name.to_owned())))?
        };
        let metadata = panes.get(session.session_name());
        let created = metadata.is_none_or(|pane| pane.pane_dead);
        anyhow::ensure!(!(created && only_if_running), PaneNotRunning);
        if let Some(metadata) = metadata.filter(|pane| pane.pane_dead) {
            let identity = tmux::ToolSession::legacy_identity(metadata)?;
            session.kill_verified(
                &self.id,
                tool_name,
                &identity,
                adoption
                    .map(|adoption| adoption.server.as_ref())
                    .or(metadata.server.as_deref()),
            )?;
        }
        if created {
            session.create_with_size(
                &self.project_path,
                &tool.command,
                size,
                &self.effective_profile(),
                &self.id,
                tool_name,
            )?;
        }
        let branch = self
            .worktree_info
            .as_ref()
            .map(|worktree| worktree.branch.as_str())
            .or_else(|| {
                self.workspace_info
                    .as_ref()
                    .map(|workspace| workspace.branch.as_str())
            });
        crate::tmux::status_bar::apply_all_tmux_options(
            session.session_name(),
            &format!("{} ({tool_name})", self.title),
            branch,
            None,
            &self.effective_profile(),
        );
        Ok((session, created))
    }

    pub fn terminal_tmux_session(&self) -> Result<tmux::TerminalSession> {
        self.terminal_tmux_session_indexed(0)
    }

    /// Paired host terminal at `index`. Index 0 is the historical single
    /// terminal (the only one the TUI uses); index >= 1 are the additional
    /// web dashboard terminal tabs (#2437).
    pub fn terminal_tmux_session_indexed(&self, index: u32) -> Result<tmux::TerminalSession> {
        tmux::TerminalSession::new_indexed(&self.id, &self.title, index)
    }

    pub fn has_terminal(&self) -> bool {
        self.terminal_info
            .as_ref()
            .map(|t| t.created)
            .unwrap_or(false)
    }

    pub fn start_terminal_with_size(&mut self, size: Option<(u16, u16)>) -> Result<()> {
        self.start_terminal_with_size_indexed(0, size)
    }

    pub fn start_terminal_with_size_indexed(
        &mut self,
        index: u32,
        size: Option<(u16, u16)>,
    ) -> Result<()> {
        let storage = crate::session::Storage::open_unwatched(&self.effective_profile())?;
        self.start_terminal_with_size_indexed_in(index, size, &storage, None, false)
            .map(|_| ())
    }

    pub fn start_terminal_with_size_indexed_in(
        &mut self,
        index: u32,
        size: Option<(u16, u16)>,
        store: &dyn crate::session::SessionStore,
        selected: Option<(crate::time::Timestamp, u64)>,
        only_if_running: bool,
    ) -> Result<(tmux::TerminalSession, bool)> {
        let (_title, _lifecycle) = self.acquire_auxiliary_locks_in(store)?;
        anyhow::ensure!(
            selected.is_none_or(|(created, generation)| {
                self.created_at == created && self.lifecycle_generation == generation
            }),
            LifecycleReservationError::Superseded
        );
        crate::tmux::refresh_session_cache();
        let session = self.terminal_tmux_session_indexed(index)?;
        let exists = session.exists_live();
        let is_new = !exists || session.is_pane_dead();
        anyhow::ensure!(!(is_new && only_if_running), refuse_start(session.name()));
        if is_new {
            if exists {
                session.kill()?;
            }
            session.create_with_size(&self.project_path, None, size, &self.effective_profile())?;
            self.apply_terminal_tmux_options(index);
        }

        // Only terminal zero has a persisted cache flag.
        if index == 0 {
            store.update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == self.id)
                    .ok_or(LifecycleReservationError::Superseded)?;
                row.terminal_info = Some(TerminalInfo { created: true });
                Ok(())
            })?;
            self.terminal_info = Some(TerminalInfo { created: true });
        }

        Ok((session, is_new))
    }

    pub fn kill_terminal(&self) -> Result<()> {
        self.kill_terminal_indexed(0)
    }

    pub fn kill_terminal_indexed(&self, index: u32) -> Result<()> {
        let session = self.terminal_tmux_session_indexed(index)?;
        if session.exists() {
            session.kill()?;
        }
        Ok(())
    }

    /// Remove a shell-exit tombstone left by `remain-on-exit`.
    pub fn kill_terminal_if_dead_indexed(&self, index: u32) -> Result<bool> {
        let session = self.terminal_tmux_session_indexed(index)?;
        if session.exists() && session.is_pane_dead() {
            session.kill()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn container_terminal_tmux_session(&self) -> Result<tmux::ContainerTerminalSession> {
        self.container_terminal_tmux_session_indexed(0)
    }

    pub fn container_terminal_tmux_session_indexed(
        &self,
        index: u32,
    ) -> Result<tmux::ContainerTerminalSession> {
        tmux::ContainerTerminalSession::new_indexed(&self.id, &self.title, index)
    }

    pub fn has_container_terminal(&self) -> bool {
        self.container_terminal_tmux_session()
            .map(|s| s.exists())
            .unwrap_or(false)
    }

    pub fn start_container_terminal_with_size(&mut self, size: Option<(u16, u16)>) -> Result<()> {
        self.start_container_terminal_with_size_indexed(0, size)
    }

    pub fn start_container_terminal_with_size_indexed(
        &mut self,
        index: u32,
        size: Option<(u16, u16)>,
    ) -> Result<()> {
        let storage = crate::session::Storage::open_unwatched(&self.effective_profile())?;
        self.start_container_terminal_with_hook_in(
            index,
            size,
            &storage,
            false,
            |_| Ok(()),
            Self::mint_before_start_env,
        )
        .map(|_| ())
    }

    pub fn start_container_terminal_with_hook_in(
        &mut self,
        index: u32,
        size: Option<(u16, u16)>,
        store: &dyn crate::session::SessionStore,
        only_if_running: bool,
        admit: impl FnOnce(&Self) -> Result<()>,
        mut run_hook: impl BeforeStartHook,
    ) -> Result<(tmux::ContainerTerminalSession, bool)> {
        let mut ownership = Some(self.acquire_auxiliary_locks_in(store)?);
        admit(self)?;
        anyhow::ensure!(
            self.is_sandboxed(),
            "Cannot create container terminal for non-sandboxed session"
        );
        tmux::refresh_session_cache();
        let session = self.container_terminal_tmux_session_indexed(index)?;
        if session.exists_live() && !session.is_pane_dead() {
            return Ok((session, false));
        }
        anyhow::ensure!(!only_if_running, refuse_start(session.name()));
        let generation =
            self.acquire_lifecycle_reservation(store, LifecycleOperation::Launch, None)?;
        let mut agent_gone = false;
        let mut older = self.older_sandbox_pins.clone();
        older.extend(self.current_sandbox_pin().cloned());
        let result = (|| {
            let (container, _) = self.ensure_container_for_terminal_in(
                store,
                &tokio_util::sync::CancellationToken::new(),
                None,
                // The title and lifecycle locks are given up around the hook and taken back,
                // in that order, once the slot is free and the caller's own locks are back.
                Releasing::new(
                    (&mut run_hook, &mut ownership, false),
                    |(inner, ownership, released), instance, config| {
                        drop(ownership.take());
                        *released = true;
                        inner.run(instance, config)
                    },
                    |(inner, ownership, released), instance| {
                        let result = inner.restore(instance);
                        if !std::mem::take(released) {
                            return result;
                        }
                        let title = crate::session::acquire_session_title_lock(&instance.id)?;
                        let lifecycle = store
                            .storage()
                            .acquire_instance_lifecycle_lock(&instance.id)?;
                        **ownership = Some((title, lifecycle));
                        store.check_available()?;
                        instance.reconcile_from_store(store)?;
                        instance.ensure_startable()?;
                        anyhow::ensure!(
                            instance.lifecycle_reservation_is_owned(
                                LifecycleOperation::Launch,
                                generation
                            ),
                            LifecycleReservationError::Superseded
                        );
                        result
                    },
                ),
            )?;
            let sandbox = self
                .sandbox_info
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("sandbox_info missing for sandboxed session"))?;

            let config = store.launch_configuration(self.repo_config_path())?;
            let managed_codex_home = container_config::managed_codex_home(
                &self.tool,
                Some(&self.get_tool_command()),
                &self.source_profile,
                &self.id,
            )?;
            let env_info = build_docker_env_args_with_managed_codex_home(
                config.sandbox(),
                sandbox,
                managed_codex_home.as_deref(),
            );
            let env_part = if env_info.docker_args.is_empty() {
                String::new()
            } else {
                format!("{} ", env_info.docker_args)
            };

            // Bare-repository worktrees have a distinct container path.
            let container_workdir = self.container_workdir();

            let resolver_command =
                container_terminal_autodetect_command("/etc/passwd", "/etc/shells");
            let cmd = container.exec_command(
                Some(&container_terminal_exec_options(
                    &container_workdir,
                    &env_part,
                )),
                &resolver_command,
                true,
            );

            // Values ride the protected env-file, never the host shell or runtime
            // process env. See [`crate::session::environment::DockerExecEnv`].
            let session = self.container_terminal_tmux_session_indexed(index)?;
            let is_new = if session.exists_live() {
                if session.is_pane_dead() {
                    session.kill()?;
                    true
                } else {
                    false
                }
            } else {
                true
            };
            if is_new {
                agent_gone = matches!(
                    tmux::unique_agent_session_presence(&self.id),
                    Ok(tmux::SessionExistence::Absent)
                );
                let session = tmux::Session::for_container_terminal(&session);
                session.create_with_size_env_and_container_env(
                    &self.project_path,
                    Some(&cmd),
                    size,
                    &self.effective_profile(),
                    &[],
                    &env_info.env,
                    None,
                )?;
                self.apply_container_terminal_tmux_options(index);
            }

            Ok((session, is_new))
        })();
        match result {
            Ok(outcome) => {
                // The agent, or another terminal, may still run in the container this one replaced.
                older.retain(|pin| {
                    // An Apple ID is only a name, which two routes can give different guests.
                    let replaced = self.sandbox_pin.as_ref().is_none_or(|current| {
                        current.container_id != pin.container_id
                            || current.runtime.kind != pin.runtime.kind
                            || (pin.runtime.kind
                                == crate::session::ContainerRuntimeName::AppleContainer
                                && current.runtime != pin.runtime)
                    });
                    replaced && pin.runtime.may_run(&pin.container_id)
                });
                self.older_sandbox_pins = older;
                self.sandbox_launch = store.update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == self.id)
                        .ok_or(LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(
                        row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                        LifecycleReservationError::Superseded
                    );
                    let launched = row.sandbox_launch.take();
                    row.adopt_built_sandbox(self);
                    row.older_sandbox_pins.clone_from(&self.older_sandbox_pins);
                    // An agent may still run in the older container; its restart stops it by
                    // this record.
                    if !agent_gone {
                        row.sandbox_launch = launched;
                    }
                    row.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                    Ok(row.sandbox_launch.clone())
                })?;
                self.lifecycle_reservation = None;
                Ok(outcome)
            }
            Err(error) => {
                if let Err(release_error) = store.update(|rows, _| {
                    if let Some(row) = rows.iter_mut().find(|row| row.id == self.id) {
                        row.release_lifecycle_reservation_if_owned(
                            LifecycleOperation::Launch,
                            generation,
                        );
                    }
                    Ok(())
                }) {
                    return Err(release_error.context(error));
                }
                if self.lifecycle_generation == generation {
                    self.lifecycle_reservation = None;
                }
                Err(error)
            }
        }
    }

    pub fn kill_container_terminal(&self) -> Result<()> {
        self.kill_container_terminal_indexed(0)
    }

    pub fn kill_container_terminal_indexed(&self, index: u32) -> Result<()> {
        let session = self.container_terminal_tmux_session_indexed(index)?;
        if session.exists() {
            session.kill()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Writes from a child `sh` so this binary never holds the writable descriptor: a concurrent
    /// spawn forking inside that window would make the later execve fail with ETXTBSY.
    fn write_executable(path: &std::path::Path, contents: &str) {
        let status = Command::new("/bin/sh")
            .args(["-c", r#"printf %s "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(contents)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "writing {}", path.display());
    }

    #[test]
    fn container_terminal_command_preserves_runtime_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let runtime_driver = r#"#!/bin/sh
[ "$1" = exec ] || exit 90
shift
[ "$1" = -it ] || exit 91
shift
[ "$1" = -w ] || exit 92
printf '%s' "$2" > "$ARGS_FILE"
shift 2
if [ "${1-}" = --env-file ]; then
    [ "$2" = /dev/fd/9 ] || exit 93
    shift 2
fi
[ "$1" = test-container ] || exit 94
shift
exec /usr/bin/env -i PATH="$TARGET_PATH" SHELL="$FALLBACK_SHELL" "$@"
"#;
        for binary in ["docker", "podman", "container"] {
            write_executable(&temp.path().join(binary), runtime_driver);
        }
        write_executable(&temp.path().join("id"), "#!/bin/sh\nprintf 2999\n");
        let fallback_shell = temp.path().join("bash");
        write_executable(&fallback_shell, "#!/bin/sh\nprintf 'WRONG_FALLBACK\\n'\n");

        let fixtures = temp.path().join("fixtures'quoted");
        std::fs::create_dir(&fixtures).unwrap();
        let passwd_shell = fixtures.join("custom-authorized-shell");
        write_executable(
            &passwd_shell,
            "#!/bin/sh\nprintf 'RUNTIME argc=%s shell=%s\\n' \"$#\" \"$SHELL\"\n",
        );
        let passwd_file = fixtures.join("passwd");
        std::fs::write(
            &passwd_file,
            format!("test:x:2999:2999::/tmp:{}\n", passwd_shell.display()),
        )
        .unwrap();
        let shells_file = fixtures.join("shells");
        std::fs::write(&shells_file, format!("{}\n", passwd_shell.display())).unwrap();
        let resolver_command = container_terminal_autodetect_command(
            passwd_file.to_str().unwrap(),
            shells_file.to_str().unwrap(),
        );

        let injection_marker = temp.path().join("injected");
        let workdir = format!(
            "/workspace/project\nline\rcarriage' ; printf PWNED > {}; #",
            injection_marker.display()
        );
        let options = container_terminal_exec_options(&workdir, "--env-file /dev/fd/9 ");

        for (binary, runtime) in [
            ("docker", crate::containers::ContainerRuntime::docker()),
            ("podman", crate::containers::ContainerRuntime::podman()),
            (
                "container",
                crate::containers::ContainerRuntime::apple_container(),
            ),
        ] {
            let args_file = temp.path().join(format!("args-{binary}"));
            let command =
                runtime.exec_command("test-container", Some(&options), &resolver_command, true);
            let output = Command::new("/bin/sh")
                .args(["-c", &command])
                .env_clear()
                .env("PATH", temp.path())
                .env("ARGS_FILE", &args_file)
                .env("TARGET_PATH", temp.path())
                .env("FALLBACK_SHELL", &fallback_shell)
                .output()
                .unwrap();

            assert!(
                output.status.success(),
                "{binary}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read(&args_file).unwrap(), workdir.as_bytes());
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("RUNTIME argc=0 shell={}\n", passwd_shell.display()),
                "{binary}"
            );
        }
        assert!(!injection_marker.exists());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn paired_terminal_runtime_change_keeps_running_only_copy() -> anyhow::Result<()> {
        use crate::containers::{ContainerRuntime, DockerContainer, RuntimeExecutionSnapshot};
        use crate::session::{test_support, ContainerRuntimeName, SandboxPin};

        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let home = test_support::isolate_app_dir();
        let runtime = test_support::FakeAppleContainer::new(home.path());
        let mut row = Instance::new("only-copy", &test_support::project_dir(home.path()));
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.runtime = crate::session::View::Structured;
        row.agent_name = Some("codex".into());
        row.terminal_rebind_pending = true;
        row.acp_session_id = Some("source-conversation".into());
        row.sandbox_info = Some(SandboxInfo {
            container_id: Some("old-container".into()),
            container_name: DockerContainer::generate_name(&row.id),
            container_runtime: Some(ContainerRuntimeName::AppleContainer),
            ..test_support::sandbox_fixture()
        });
        row.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
        super::super::test_helpers::admit_sandbox_fixture(&row);
        runtime.create_old(&row.id, true, false, &[]);
        let pin = SandboxPin {
            runtime: RuntimeExecutionSnapshot::capture(&ContainerRuntime::apple_container())?,
            container_id: "old-container".into(),
        };
        row.sandbox_pin = Some(pin.clone());
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = ContainerRuntimeName::Docker;
        })?;
        let store = crate::session::Storage::new_unwatched("default")?;
        store.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        runtime.forget_calls();

        let error = row
            .start_container_terminal_with_size(None)
            .expect_err("a paired shell cannot replace the only conversation copy");
        assert!(error.is::<crate::session::SandboxRefusal>(), "{error:#}");
        assert!(error.to_string().contains("saved only inside"), "{error:#}");
        assert!(runtime.calls("stop").is_empty(), "{error:#}");
        assert!(runtime.calls("delete").is_empty(), "{error:#}");
        assert!(DockerContainer::recorded(&pin.runtime, &pin.container_id).is_running()?);
        let stored = store.load()?.remove(0);
        for source in [&row, &stored] {
            assert_eq!(source.runtime, crate::session::View::Structured);
            assert_eq!(source.tool, "claude");
            assert_eq!(source.agent_name.as_deref(), Some("codex"));
            assert!(source.terminal_rebind_pending);
            assert_eq!(
                source.acp_session_id.as_deref(),
                Some("source-conversation")
            );
            assert_eq!(source.sandbox_pin.as_ref(), Some(&pin));
            assert!(!source.terminal_destination_preflight);
            assert!(source.lifecycle_reservation.is_none());
        }
        Ok(())
    }

    /// Same-name Apple guests on different routes remain separate Stop targets after adoption.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn paired_terminal_retains_same_named_apple_guest_for_stop() -> anyhow::Result<()> {
        use crate::containers::{ContainerRuntime, DockerContainer, RuntimeExecutionSnapshot};
        use crate::session::{test_support, ContainerRuntimeName, SandboxPin};
        use crate::tmux::test_helpers::TmuxTestSession;

        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        let home = test_support::isolate_app_dir();
        let mut row = Instance::new("same-name", &test_support::project_dir(home.path()));
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.runtime = crate::session::View::Structured;
        row.agent_name = Some("codex".into());
        row.terminal_rebind_pending = true;
        row.acp_session_id = Some("source-conversation".into());
        let name = DockerContainer::generate_name(&row.id);
        row.sandbox_info = Some(SandboxInfo {
            container_id: Some(name.clone()),
            container_name: name.clone(),
            container_runtime: Some(ContainerRuntimeName::AppleContainer),
            ..test_support::sandbox_fixture()
        });
        row.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
        super::super::test_helpers::admit_sandbox_fixture(&row);
        let create = |root: &std::path::Path| -> anyhow::Result<_> {
            let cli = test_support::FakeAppleContainer::new(root);
            cli.create_old(
                &row.id,
                true,
                true,
                &[
                    ("com.agent-of-empires.sandbox-store-generation", "2"),
                    ("com.agent-of-empires.agent-tool", "claude"),
                    ("com.agent-of-empires.shared-credential-mounts", "seen"),
                ],
            );
            let inspect = root.join("inspect");
            let mut data: serde_json::Value = serde_json::from_slice(&std::fs::read(&inspect)?)?;
            data[0]["id"] = serde_json::json!(name);
            std::fs::write(inspect, data.to_string())?;
            Ok(cli)
        };
        let old_route = {
            let _old = create(&home.path().join("saved"))?;
            RuntimeExecutionSnapshot::capture(&ContainerRuntime::apple_container())?
        };
        let selected = create(home.path())?;
        let program = home.path().join("bin/container");
        let script = std::fs::read_to_string(&program)?.replacen(
            "#!/bin/sh\n",
            "#!/bin/sh\nif [ \"$1 $2\" = 'exec -it' ]; then exec sleep 30; fi\n",
            1,
        );
        write_executable(&program, &script);
        let old_pin = SandboxPin {
            runtime: old_route,
            container_id: name.clone(),
        };
        row.sandbox_pin = Some(old_pin.clone());
        let store = crate::session::Storage::new_unwatched("default")?;
        store.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let terminal = row.container_terminal_tmux_session()?;
        let _terminal = TmuxTestSession::from_name(terminal.name());

        row.start_container_terminal_with_size(None)?;
        let live = tmux::probe_live_sessions().expect("the scan reaches tmux");
        assert!(tmux::marked_names(&live).any(|(name, kind)| {
            name == terminal.name()
                && kind == Some(tmux::SessionKind::ContainerTerminal.as_marker())
        }));
        row.kill_container_terminal()?;
        assert!(
            selected.calls("run").is_empty(),
            "the Claude guest is reused"
        );
        assert!(selected.calls("delete").is_empty());
        assert!(selected.calls("stop").is_empty());

        let stored = store.load()?.remove(0);
        for source in [&row, &stored] {
            assert_eq!(source.runtime, crate::session::View::Structured);
            assert_eq!(source.tool, "claude");
            assert_eq!(source.agent_name.as_deref(), Some("codex"));
            assert!(source.terminal_rebind_pending);
            assert_eq!(
                source.acp_session_id.as_deref(),
                Some("source-conversation")
            );
            assert!(!source.terminal_destination_preflight);
        }
        let current = stored.sandbox_pin.as_ref().expect("adopted selected guest");
        assert_eq!(current.container_id, name);
        assert_ne!(current.runtime, old_pin.runtime);
        assert_eq!(stored.older_sandbox_pins, std::slice::from_ref(&old_pin));
        let guests = [&old_pin.runtime, &current.runtime]
            .map(|route| DockerContainer::recorded(route, &name));
        for guest in &guests {
            assert!(guest.is_running()?);
        }
        crate::session::worktree_edit::stop_pinned_sandbox_container(&stored)?;
        for guest in &guests {
            assert!(!guest.is_running()?);
        }
        Ok(())
    }

    mod kill_terminal_if_dead {
        use super::*;

        fn tmux_available() -> bool {
            crate::tmux::tmux_command()
                .arg("-V")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }

        /// Manually create a tmux session under `name` with `remain-on-exit on` so the session
        /// survives the inner command's exit.
        fn spawn_remain_on_exit(name: &str, cmd: &str) {
            let output = crate::tmux::tmux_command()
                .args([
                    "new-session",
                    "-d",
                    "-s",
                    name,
                    "-x",
                    "80",
                    "-y",
                    "24",
                    cmd,
                    ";",
                    "set-option",
                    "-p",
                    "-t",
                    name,
                    "remain-on-exit",
                    "on",
                ])
                .output()
                .expect("tmux new-session");
            assert!(
                output.status.success(),
                "tmux new-session failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            crate::tmux::refresh_session_cache();
        }

        #[test]
        #[serial_test::serial]
        fn only_a_dead_terminal_pane_is_killed() {
            use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};

            if !tmux_available() {
                crate::test_require::skip_or_fail("tmux not available");
                return;
            }

            let missing = Instance::new("ktid_missing", "/tmp");
            crate::tmux::refresh_session_cache();
            assert!(
                !missing.kill_terminal_if_dead_indexed(0).unwrap(),
                "no session"
            );

            let alive = Instance::new("ktid_alive", "/tmp");
            let alive_name = crate::tmux::TerminalSession::generate_name(&alive.id, &alive.title);
            let _alive = TmuxTestSession::from_name(alive_name.clone());
            spawn_remain_on_exit(&alive_name, "sleep 30");
            let pane = only_pane_id(&alive_name);
            assert!(
                !alive.kill_terminal_if_dead_indexed(0).unwrap(),
                "live pane"
            );
            assert_eq!(only_pane_id(&alive_name), pane, "live pane survives");
            let session = alive.terminal_tmux_session().unwrap();
            assert!(session.exists() && !session.is_pane_dead());

            let dead = Instance::new("ktid_dead", "/tmp");
            let dead_name = crate::tmux::TerminalSession::generate_name(&dead.id, &dead.title);
            let _dead = TmuxTestSession::from_name(dead_name.clone());
            // `true` exits immediately; remain-on-exit keeps the session.
            spawn_remain_on_exit(&dead_name, "true");
            wait_for_pane_dead(&only_pane_id(&dead_name));
            let session = dead.terminal_tmux_session().unwrap();
            assert!(session.exists() && session.is_pane_dead());

            assert!(
                dead.kill_terminal_if_dead_indexed(0).unwrap(),
                "dead pane is killed"
            );
            assert!(!dead.terminal_tmux_session().unwrap().exists());
            assert!(
                !dead.kill_terminal_if_dead_indexed(0).unwrap(),
                "second call on a missing session"
            );
        }
    }
}
