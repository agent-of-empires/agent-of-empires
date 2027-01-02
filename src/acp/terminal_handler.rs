//! Handlers for ACP `terminal/*` requests.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::info;

use crate::acp::establishment::NativeRequestContext;
use crate::containers::container_interface::{
    docker_env_args, EnvEntry, RuntimeEnvArgs, TargetEnvFile,
};
use crate::process::worker_registry::{RegistryBusy, RegistryGuard};
use crate::session::StorageFlock;

/// Routing target for a terminal command.
#[derive(Debug, Clone)]
pub struct TerminalSandbox {
    pub container_name: String,
    /// Resolved env entries to forward into the container for this command.
    pub env_entries: Vec<EnvEntry>,
}

#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("terminal {0} does not exist")]
    UnknownTerminal(String),
    #[error("terminal authority refused: {0}")]
    Authority(String),
}

/// Wait for lifecycle/registry contention before starting a terminal effect.
/// Each attempt checks the same captured source; a refusal is never retried.
pub(super) async fn terminal_authority<'a>(
    source: Option<&'a NativeRequestContext>,
    acquire: impl Fn(&'a NativeRequestContext) -> anyhow::Result<(StorageFlock, RegistryGuard<'a>)>,
) -> Result<Option<(StorageFlock, RegistryGuard<'a>)>, TerminalError> {
    let Some(source) = source else {
        return Ok(None);
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match acquire(source) {
                Ok(guard) => return Ok(Some(guard)),
                Err(error) if error.is::<RegistryBusy>() => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(error) => return Err(TerminalError::Authority(error.to_string())),
            }
        }
    })
    .await
    .map_err(|_| TerminalError::Authority(RegistryBusy.to_string()))?
}

/// Identifier returned to the agent on `terminal/create`.
pub type TerminalId = Arc<str>;

/// One terminal's captured output and exit status.
#[derive(Debug, Clone)]
pub struct TerminalOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

/// Per-session terminal manager.
#[derive(Debug, Clone, Default)]
pub struct TerminalManager {
    inner: Arc<Mutex<TerminalManagerInner>>,
}

#[derive(Debug, Default)]
struct TerminalManagerInner {
    outputs: std::collections::HashMap<TerminalId, Arc<TerminalEntry>>,
}

#[derive(Debug)]
struct TerminalEntry {
    id: TerminalId,
    output: TerminalOutput,
    source: Option<Arc<NativeRequestContext>>,
}

/// Pins the actual allocation, not a terminal ID to look up after waiting.
#[derive(Debug, Clone)]
pub(crate) struct CapturedTerminal {
    entry: Arc<TerminalEntry>,
}

impl CapturedTerminal {
    pub(crate) async fn with_output<T>(
        &self,
        read: impl FnOnce(&TerminalOutput) -> T,
    ) -> Result<T, TerminalError> {
        let _source = terminal_authority(
            self.entry.source.as_deref(),
            NativeRequestContext::try_owned_resource_guard,
        )
        .await?;
        Ok(read(&self.entry.output))
    }
}

/// Build the `docker exec` argv and environment channels for a sandboxed
/// `terminal/create` request.
pub(crate) fn build_sandbox_exec_args(
    sandbox: &TerminalSandbox,
    cwd: &std::path::Path,
    command: &str,
    args: &[String],
) -> RuntimeEnvArgs {
    let env = docker_env_args(&sandbox.env_entries);
    let mut full_args: Vec<String> = vec![
        "exec".into(),
        "-w".into(),
        cwd.to_string_lossy().into_owned(),
    ];
    full_args.extend(env.argv);
    full_args.push(sandbox.container_name.clone());
    full_args.push(command.to_string());
    full_args.extend(args.iter().cloned());
    RuntimeEnvArgs {
        argv: full_args,
        ..env
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn a one-shot terminal: run a command, wait for exit, capture
    /// stdout/stderr.
    pub(crate) async fn create_and_run(
        &self,
        session_id: &str,
        command: (&str, Vec<String>),
        cwd: PathBuf,
        sandbox: Option<&TerminalSandbox>,
        source: Option<Arc<NativeRequestContext>>,
        spawn: impl FnOnce(&mut Command) -> Result<tokio::process::Child, TerminalError>,
    ) -> Result<TerminalId, TerminalError> {
        let (command, args) = command;
        let id: TerminalId = format!("term-{}", uuid::Uuid::new_v4().simple()).into();
        info!(
            target: "acp.terminal",
            session = %session_id,
            terminal = %id,
            command = %command,
            cwd = %cwd.display(),
            sandboxed = sandbox.is_some(),
            "terminal/create"
        );

        let mut child = {
            let mut command = match sandbox {
                Some(s) => {
                    let runtime = crate::containers::get_container_runtime();
                    let env = build_sandbox_exec_args(s, &cwd, command, &args);
                    let mut command = Command::new(runtime.base.binary);
                    command.args(&env.argv);
                    for (key, value) in &env.inherit {
                        command.env(key, value);
                    }
                    // Before the env-file below, which the runtime does inherit.
                    crate::process::close_descriptors_on_exec(command.as_std_mut());
                    if let Some(file) = TargetEnvFile::create(&env.target_env)? {
                        file.attach(command.as_std_mut())?;
                    }
                    command
                }
                None => {
                    let mut command = Command::new(command);
                    command.args(args).current_dir(cwd);
                    crate::process::close_descriptors_on_exec(command.as_std_mut());
                    command
                }
            };
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(unix)]
            command.process_group(0);
            // Original I/O and connection admission cover spawn, never the output await.
            spawn(&mut command)?
        };

        // A dropped future (force-stop / cancel-escalation) must take the
        // child's descendants down too; `kill_on_drop` only reaches the child.
        let mut group = GroupKillGuard(child.id());
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (mut out_pipe, mut err_pipe) = (child.stdout.take(), child.stderr.take());
        // Drain both pipes concurrently; sequential reads deadlock on a full pipe.
        tokio::try_join!(
            async {
                match out_pipe.as_mut() {
                    Some(p) => p.read_to_end(&mut stdout).await.map(drop),
                    None => Ok(()),
                }
            },
            async {
                match err_pipe.as_mut() {
                    Some(p) => p.read_to_end(&mut stderr).await.map(drop),
                    None => Ok(()),
                }
            },
        )?;
        // An unreaped leader keeps its pgid reserved, so the guard stays safe until wait() returns.
        let status = child.wait().await;
        // Reaped: the pid may be recycled, so do not killpg it.
        group.disarm();
        let status = status?;
        let output = TerminalOutput {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            exit_code: status.code(),
        };

        let entry = Arc::new(TerminalEntry {
            id: Arc::clone(&id),
            output,
            source,
        });
        self.inner
            .lock()
            .expect("terminal manager lock")
            .outputs
            .insert(Arc::clone(&id), entry);
        Ok(id)
    }

    /// Capture the original entry before a callback can suspend.
    pub(crate) fn capture(
        &self,
        terminal_id: &str,
        caller: Option<&NativeRequestContext>,
    ) -> Result<CapturedTerminal, TerminalError> {
        let entry = self
            .inner
            .lock()
            .expect("terminal manager lock")
            .outputs
            .get(terminal_id)
            .cloned()
            .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.into()))?;
        let owned = match (entry.source.as_deref(), caller) {
            (Some(source), Some(caller)) => source.same_callback_source(caller),
            (None, None) => true,
            _ => false,
        };
        if !owned {
            return Err(TerminalError::Authority(
                "terminal original source changed".into(),
            ));
        }
        Ok(CapturedTerminal { entry })
    }

    /// Remove only the captured allocation. Repeated cleanup stays idempotent.
    pub(crate) async fn release(&self, terminal: &CapturedTerminal) -> Result<(), TerminalError> {
        let _source = terminal_authority(
            terminal.entry.source.as_deref(),
            NativeRequestContext::try_owned_resource_guard,
        )
        .await?;
        let mut inner = self.inner.lock().expect("terminal manager lock");
        if inner
            .outputs
            .get(terminal.entry.id.as_ref())
            .is_some_and(|entry| Arc::ptr_eq(entry, &terminal.entry))
        {
            inner.outputs.remove(terminal.entry.id.as_ref());
        }
        Ok(())
    }
}

/// SIGKILLs the child's process group on drop unless disarmed.
struct GroupKillGuard(Option<u32>);

impl GroupKillGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKillGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            crate::process::worker::kill_process_group(pgid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn sandboxed_run_hands_the_runtime_its_env_file() {
        use crate::session::test_support::{isolate_app_dir, write_script, EnvGuard};
        let _app = isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        write_script(&bin.path().join("docker"), "cat /dev/fd/9");
        let path = format!(
            "{}:{}",
            bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(&[("PATH", path.as_str())]);
        let sandbox = TerminalSandbox {
            container_name: "aoe-sandbox-test".into(),
            env_entries: vec![EnvEntry::Literal {
                key: "TERM".into(),
                value: "xterm".into(),
            }],
        };
        let mgr = TerminalManager::new();
        let id = mgr
            .create_and_run(
                "s-env-file",
                ("true", vec![]),
                bin.path().to_path_buf(),
                Some(&sandbox),
                None,
                |command| Ok(command.spawn()?),
            )
            .await
            .unwrap();
        mgr.capture(&id, None)
            .unwrap()
            .with_output(|out| assert_eq!(out.stdout, "TERM=xterm\n", "{}", out.stderr))
            .await
            .unwrap();
    }

    /// Dropping `create_and_run` must kill the command's descendants, not
    /// only the command itself.
    #[tokio::test]
    async fn dropped_run_kills_descendants() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = r#"sleep 600 & echo $! > "$1"; wait"#.to_string();
        let mgr = TerminalManager::new();
        let cwd = dir.path().to_path_buf();
        let path = pidfile.display().to_string();
        let task = tokio::spawn(async move {
            mgr.create_and_run(
                "s-orphan",
                ("sh", vec!["-c".into(), script, "sh".into(), path]),
                cwd,
                None,
                None,
                |command| Ok(command.spawn()?),
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(tokio::time::Instant::now() < deadline, "no pid file");
            tokio::task::yield_now().await;
        };
        task.abort();
        if let Err(error) = task.await {
            assert!(error.is_cancelled(), "{error}");
        }
        let gone = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while crate::process::process_executing(pid).unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        if !gone {
            _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
        assert!(gone, "descendant {pid} survived the dropped run");
    }

    /// A run that finishes normally must not signal the group: the leader is
    /// reaped and a background job outside the pipes may outlive it.
    #[tokio::test]
    async fn completed_run_leaves_group_alone() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = r#"sleep 600 >/dev/null 2>&1 & echo $! > "$1""#.to_string();
        let mgr = TerminalManager::new();
        mgr.create_and_run(
            "s-completed",
            (
                "sh",
                vec![
                    "-c".into(),
                    script,
                    "sh".into(),
                    pidfile.display().to_string(),
                ],
            ),
            dir.path().to_path_buf(),
            None,
            None,
            |command| Ok(command.spawn()?),
        )
        .await
        .unwrap();
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut alive = true;
        let window = tokio::time::Instant::now() + std::time::Duration::from_millis(300);
        while alive && tokio::time::Instant::now() < window {
            alive = crate::process::process_executing(pid).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        assert!(alive, "completed run killed the group");
    }

    /// Both pipes must be drained concurrently or a writer fills its buffer
    /// and blocks forever.
    #[tokio::test]
    async fn large_pipes_drain_without_deadlocking() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        // (session, shell script, trimmed stdout len, stderr len)
        let cases: [(&str, &str, usize, usize); 2] = [
            (
                "s-large-stderr",
                "head -c 204800 /dev/zero | tr '\\0' 'x' >&2; echo done",
                4,
                204_800,
            ),
            (
                "s-both-pipes",
                "head -c 204800 /dev/zero | tr '\\0' 'o' \
                 & head -c 204800 /dev/zero | tr '\\0' 'e' >&2 \
                 & wait",
                204_800,
                204_800,
            ),
        ];
        for (session, script, stdout_len, stderr_len) in cases {
            let mgr = TerminalManager::new();
            let run = mgr.create_and_run(
                session,
                ("sh", vec!["-c".into(), script.into()]),
                std::env::temp_dir(),
                None,
                None,
                |command| Ok(command.spawn()?),
            );
            let id = tokio::time::timeout(std::time::Duration::from_secs(5), run)
                .await
                .unwrap_or_else(|_| {
                    panic!("{session}: create_and_run hung; pipe deadlock regressed")
                })
                .expect("create_and_run failed");
            mgr.capture(&id, None)
                .unwrap()
                .with_output(|out| {
                    assert_eq!(out.stdout.trim_end().len(), stdout_len, "{session}");
                    assert_eq!(out.stderr.len(), stderr_len, "{session}");
                    assert_eq!(out.exit_code, Some(0), "{session}");
                })
                .await
                .unwrap();
        }
    }

    #[test]
    fn sandbox_exec_args_place_env_flags_before_the_container() {
        let entries = vec![
            EnvEntry::Inherit {
                key: "GH_TOKEN".into(),
                value: "ghp_secret".into(),
            },
            EnvEntry::Literal {
                key: "TERM".into(),
                value: "xterm".into(),
            },
        ];
        // (env entries, command, args, expected argv tail after `exec -w /workspace`)
        type Case<'a> = (Vec<EnvEntry>, &'a str, Vec<String>, Vec<&'a str>);
        let cases: [Case; 2] = [
            (
                entries,
                "gh",
                vec!["pr".into(), "list".into()],
                vec![
                    "-e",
                    "GH_TOKEN",
                    "--env-file",
                    "/dev/fd/9",
                    "aoe-sandbox-test",
                    "gh",
                    "pr",
                    "list",
                ],
            ),
            (
                vec![],
                "echo",
                vec!["hi".into()],
                vec!["aoe-sandbox-test", "echo", "hi"],
            ),
        ];
        for (env_entries, command, args, tail) in cases {
            let (inherits, targets): (Vec<_>, Vec<_>) = env_entries
                .iter()
                .partition(|e| matches!(e, EnvEntry::Inherit { .. }));
            let pairs = |entries: Vec<&EnvEntry>| {
                entries
                    .into_iter()
                    .map(|e| (e.key().to_string(), e.value().to_string()))
                    .collect::<Vec<_>>()
            };
            let (inherits, targets) = (pairs(inherits), pairs(targets));
            let sandbox = TerminalSandbox {
                container_name: "aoe-sandbox-test".into(),
                env_entries,
            };
            let RuntimeEnvArgs {
                argv,
                inherit,
                target_env,
            } = build_sandbox_exec_args(
                &sandbox,
                std::path::Path::new("/workspace"),
                command,
                &args,
            );
            let want: Vec<String> = ["exec", "-w", "/workspace"]
                .into_iter()
                .chain(tail)
                .map(str::to_string)
                .collect();
            assert_eq!(argv, want, "{command}");
            // An inherited value reaches `cmd.env`, a literal only the env-file.
            assert_eq!(inherit, inherits, "{command}");
            assert_eq!(target_env, targets, "{command}");
            assert!(!argv.iter().any(|a| a.contains("ghp_secret")), "{command}");
        }
    }
}
