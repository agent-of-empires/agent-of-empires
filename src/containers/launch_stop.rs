//! Stops what a sandboxed launch left running in its container. Stopping the pane only ends the
//! runtime's exec client; the Agent and everything it started keep running in the container.
//! A backgrounded process is reparented to the container's init, so membership comes from the
//! launch marker every sandboxed launch exports ([`crate::hooks::SESSION_SOURCE_ENV`]), not from
//! a process tree.

use std::time::Duration;

use anyhow::{ensure, Context, Result};

use super::ContainerExecutionSnapshot;

/// Bounds the stop exec: its TERM and KILL waits plus the scans between them.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// `$1` is the launch's id, `$2` the proc root (`/proc` unless a test passes one). Signals every
/// live process whose environment carries this launch's marker: TERM, then KILL for what is left
/// after about 2 s, reading `/proc` again on every pass. The wait step is 0.2 s, or 1 s with
/// fewer passes when `sleep` takes only whole seconds, so both waits total about 3 s. No
/// environment value is printed. Prints `survived <n>`.
pub(crate) const STOP_SCRIPT: &str = r#"l=$1 r=$2
pick() {
  for d in "$r"/[0-9]*; do
    grep -qzxF -- "AOE_SESSION_SOURCE=$l" "$d/environ" 2>/dev/null || continue
    s=$(cat "$d/stat" 2>/dev/null) || continue
    set -- ${s##*") "}
    [ "$1" != Z ] && [ "$1" != X ] && echo "${d##*/}"
  done
}
wait_gone() {
  i=0
  while [ $i -lt "$1" ] && [ -n "$(pick)" ]; do
    sleep $s
    i=$((i + 1))
  done
}
if sleep 0.2 2>/dev/null; then s=0.2 n=10 m=5; else s=1 n=2 m=1; fi
v=$(pick)
[ -n "$v" ] && kill -TERM $v 2>/dev/null
wait_gone $n
v=$(pick)
[ -n "$v" ] && kill -KILL $v 2>/dev/null
wait_gone $m
n=0
for p in $(pick); do n=$((n + 1)); done
printf 'survived %s\n' "$n"
"#;

/// Stops this launch's processes in the container. An error when the exec fails or any survive.
pub(crate) fn stop(container: &ContainerExecutionSnapshot, launch_id: &str) -> Result<()> {
    let args = ["/bin/sh", "-c", STOP_SCRIPT, "sh", launch_id, "/proc"].map(String::from);
    let output = container
        .runtime
        .exec_output(&container.id, &args, STOP_TIMEOUT)?;
    ensure!(
        output.status.success(),
        "container stop exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let survived: usize = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("survived "))
        .context("container stop gave no count")?
        .trim()
        .parse()
        .context("container stop count")?;
    ensure!(
        survived == 0,
        "{survived} processes of the old launch survived the container stop"
    );
    Ok(())
}

/// A runtime program for tests: it writes its argv, NUL-separated, to `dir/argv`, then runs
/// `tail` as shell with the same arguments.
#[cfg(test)]
pub(crate) fn fake_container(
    dir: &std::path::Path,
    name: &str,
    tail: &str,
) -> ContainerExecutionSnapshot {
    use std::os::unix::fs::PermissionsExt;

    let program = dir.join(name);
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > '{}'\n{tail}\n",
            dir.join("argv").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    ContainerExecutionSnapshot {
        runtime: super::RuntimeExecutionSnapshot {
            kind: crate::session::ContainerRuntimeName::Docker,
            program,
            cwd: dir.to_path_buf(),
            endpoint: String::new(),
            local_mounts: true,
            routing: Vec::new(),
            global_arguments: Vec::new(),
        },
        name: "aoe-test".into(),
        id: "container-id".into(),
        mounts: Vec::new(),
        shadow_mounts: Vec::new(),
    }
}

/// The argv [`fake_container`] last recorded in `dir`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn recorded_argv(dir: &std::path::Path) -> Vec<String> {
    std::fs::read(dir.join("argv"))
        .unwrap()
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Kills on drop what a stop test started, so a failed assertion leaves nothing running.
    struct Started(Vec<(&'static str, std::process::Child)>);

    impl Drop for Started {
        fn drop(&mut self) {
            for (_, child) in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn spawn_marked(argv: &[&str], marker: Option<&str>) -> std::process::Child {
        let mut command = std::process::Command::new(argv[0]);
        command.args(&argv[1..]).env_remove("AOE_SESSION_SOURCE");
        if let Some(marker) = marker {
            command.env("AOE_SESSION_SOURCE", marker);
        }
        command.spawn().unwrap()
    }

    /// The stop, on real processes: the script's proc root holds only this test's processes, so
    /// nothing else on the machine is read or signalled. This launch's go, a TERM-ignoring one
    /// by KILL; an earlier launch's, a prefix of this launch's id, and an unmarked one stay.
    #[test]
    fn the_stop_takes_only_this_launch_s_processes() {
        use std::os::unix::process::ExitStatusExt;

        let current = uuid::Uuid::new_v4().to_string();
        let earlier = uuid::Uuid::new_v4().to_string();
        let prefix = current[..8].to_owned();
        let sleep = ["sleep", "600"];
        let mut started = Started(vec![
            ("current", spawn_marked(&sleep, Some(&current))),
            (
                "ignores TERM",
                spawn_marked(
                    &["sh", "-c", "trap '' TERM; exec sleep 600"],
                    Some(&current),
                ),
            ),
            ("earlier", spawn_marked(&sleep, Some(&earlier))),
            ("prefix", spawn_marked(&sleep, Some(&prefix))),
            ("unmarked", spawn_marked(&sleep, None)),
        ]);
        let trapped = started.0[1].1.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read(format!("/proc/{trapped}/cmdline"))
            .unwrap()
            .starts_with(b"sleep")
        {
            assert!(std::time::Instant::now() < deadline, "the trap never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        let root = tempfile::tempdir().unwrap();
        for (_, child) in &started.0 {
            let pid = child.id();
            std::os::unix::fs::symlink(format!("/proc/{pid}"), root.path().join(pid.to_string()))
                .unwrap();
        }

        let output = std::process::Command::new("/bin/sh")
            .args(["-c", STOP_SCRIPT, "sh", &current])
            .arg(root.path())
            .env_remove("AOE_SESSION_SOURCE")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "survived 0\n",
            "{output:?}"
        );
        let outcomes: Vec<_> = started
            .0
            .iter_mut()
            .map(|(name, child)| {
                let status = child.try_wait().unwrap();
                (*name, status.map(|status| status.signal()))
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                ("current", Some(Some(15))),
                ("ignores TERM", Some(Some(9))),
                ("earlier", None),
                ("prefix", None),
                ("unmarked", None),
            ]
        );
    }

    /// The waits stay within the stop's budget whether or not `sleep` takes fractions: a
    /// whole-second-only `sleep` must not stretch the passes into seconds each. The marked process
    /// is a fake proc entry that never goes, so both waits run to their last pass.
    #[test]
    fn the_stop_waits_fit_the_timeout_on_any_sleep() {
        use std::os::unix::fs::PermissionsExt;

        let beyond_pid_max = "999999999";
        for (case, fractions, step, count) in [
            ("whole-second", false, "1", 3),
            ("fractional", true, "0.2", 16),
        ] {
            let bin = tempfile::tempdir().unwrap();
            let log = bin.path().join("sleeps");
            let check = if fractions {
                ""
            } else {
                "case $1 in *[!0-9]*) exit 1;; esac\n"
            };
            let shim = bin.path().join("sleep");
            std::fs::write(
                &shim,
                format!("#!/bin/sh\n{check}echo \"$1\" >> '{}'\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

            let current = uuid::Uuid::new_v4().to_string();
            let root = tempfile::tempdir().unwrap();
            let proc = root.path().join(beyond_pid_max);
            std::fs::create_dir(&proc).unwrap();
            std::fs::write(
                proc.join("environ"),
                format!("AOE_SESSION_SOURCE={current}\0"),
            )
            .unwrap();
            std::fs::write(proc.join("stat"), format!("{beyond_pid_max} (sleep) S 1")).unwrap();

            let path = format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", STOP_SCRIPT, "sh", &current])
                .arg(root.path())
                .env("PATH", path)
                .env_remove("AOE_SESSION_SOURCE")
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "survived 1\n",
                "{case}: {output:?}"
            );
            let slept = std::fs::read_to_string(&log).unwrap();
            assert_eq!(
                slept.lines().collect::<Vec<_>>(),
                vec![step; count],
                "{case}"
            );
        }
    }

    /// The host side of the stop: the constant script with the launch id as its own argument,
    /// and only a reported count of zero is success.
    #[test]
    fn the_stop_succeeds_only_when_nothing_survives() {
        let bin = tempfile::tempdir().unwrap();
        for (name, tail, ok) in [
            ("stopped", "echo 'survived 0'", true),
            ("survivor", "echo 'survived 2'", false),
            ("silent", "true", false),
            ("fails", "echo 'survived 0'; exit 1", false),
        ] {
            let container = fake_container(bin.path(), name, tail);
            assert_eq!(stop(&container, "launch-2").is_ok(), ok, "{name}");
            let want = [
                "exec",
                "container-id",
                "/bin/sh",
                "-c",
                STOP_SCRIPT,
                "sh",
                "launch-2",
                "/proc",
            ];
            assert_eq!(recorded_argv(bin.path()), want, "{name}");
        }
    }
}
