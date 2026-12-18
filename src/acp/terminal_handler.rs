//! Handlers for ACP `terminal/*` requests.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::info;

use crate::containers::container_interface::{
    docker_env_args, EnvEntry, RuntimeEnvArgs, TargetEnvFile,
};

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
}

/// Identifier returned to the agent on `terminal/create`.
pub type TerminalId = String;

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
    outputs: std::collections::HashMap<TerminalId, TerminalOutput>,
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
    pub async fn create_and_run(
        &self,
        session_id: &str,
        command: &str,
        args: Vec<String>,
        cwd: PathBuf,
        sandbox: Option<&TerminalSandbox>,
    ) -> Result<TerminalId, TerminalError> {
        let id = format!("term-{}", uuid::Uuid::new_v4().simple());
        info!(
            target: "acp.terminal",
            session = %session_id,
            terminal = %id,
            command = %command,
            cwd = %cwd.display(),
            sandboxed = sandbox.is_some(),
            "terminal/create"
        );

        let mut child = match sandbox {
            Some(s) => {
                let runtime = crate::containers::get_container_runtime();
                let binary = runtime.base.binary;
                let env = build_sandbox_exec_args(s, &cwd, command, &args);
                let mut cmd = Command::new(binary);
                cmd.args(&env.argv)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(unix)]
                cmd.process_group(0);
                for (k, v) in &env.inherit {
                    cmd.env(k, v);
                }
                if let Some(file) = TargetEnvFile::create(&env.target_env)? {
                    file.attach(cmd.as_std_mut())?;
                }
                cmd.spawn()?
            }
            None => {
                let mut cmd = Command::new(command);
                cmd.args(&args)
                    .current_dir(&cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(unix)]
                cmd.process_group(0);
                cmd.spawn()?
            }
        };

        // A dropped future (force-stop / cancel-escalation) must take the
        // child's descendants down too; `kill_on_drop` only reaches the child.
        let mut group = GroupKillGuard(child.id());
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (mut out_pipe, mut err_pipe) = (child.stdout.take(), child.stderr.take());
        // Reap the leader while draining: a pipe holder may exit only after it is gone.
        let (_, _, status) = tokio::try_join!(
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
            async {
                let status = child.wait().await;
                // Reaped: the pid may be recycled, so do not killpg it. Before the
                // reap the unreaped leader keeps its pgid reserved, so the guard is safe.
                group.disarm();
                status
            },
        )?;
        let output = TerminalOutput {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            exit_code: status.code(),
        };

        self.inner.lock().await.outputs.insert(id.clone(), output);
        Ok(id)
    }

    /// Returns the captured output of a terminal.
    pub async fn output(&self, terminal_id: &str) -> Result<TerminalOutput, TerminalError> {
        let inner = self.inner.lock().await;
        inner
            .outputs
            .get(terminal_id)
            .cloned()
            .ok_or_else(|| TerminalError::UnknownTerminal(terminal_id.into()))
    }

    /// Drop captured output.
    pub async fn release(&self, terminal_id: &str) {
        self.inner.lock().await.outputs.remove(terminal_id);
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
                "sh",
                vec!["-c".into(), script, "sh".into(), path],
                cwd,
                None,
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
        let _ = task.await;
        let gone = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while crate::process::process_executing(pid).unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        if !gone {
            let _ = std::process::Command::new("kill")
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
            "sh",
            vec![
                "-c".into(),
                script,
                "sh".into(),
                pidfile.display().to_string(),
            ],
            dir.path().to_path_buf(),
            None,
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
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        assert!(alive, "completed run killed the group");
    }

    /// The leader must be reaped while the pipes drain: a pipe holder that
    /// exits only after the leader is gone would otherwise hang the run.
    #[tokio::test]
    async fn leader_exit_is_not_blocked_by_a_pipe_holder() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let script = r#"parent=$$; (while kill -0 "$parent" 2>/dev/null; do sleep 0.01; done; echo done) & exit 0"#;
        let mgr = TerminalManager::new();
        let run = mgr.create_and_run(
            "s-pipe-holder",
            "sh",
            vec!["-c".into(), script.into()],
            std::env::temp_dir(),
            None,
        );
        let id = tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("create_and_run hung waiting on the pipe holder")
            .expect("create_and_run failed");
        let out = mgr.output(&id).await.unwrap();
        assert!(out.stdout.contains("done"), "stdout: {:?}", out.stdout);
        assert_eq!(out.exit_code, Some(0));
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
                "sh",
                vec!["-c".into(), script.into()],
                std::env::temp_dir(),
                None,
            );
            let id = tokio::time::timeout(std::time::Duration::from_secs(5), run)
                .await
                .unwrap_or_else(|_| {
                    panic!("{session}: create_and_run hung; pipe deadlock regressed")
                })
                .expect("create_and_run failed");
            let out = mgr.output(&id).await.unwrap();
            assert_eq!(out.stdout.trim_end().len(), stdout_len, "{session}");
            assert_eq!(out.stderr.len(), stderr_len, "{session}");
            assert_eq!(out.exit_code, Some(0), "{session}");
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
