//! Process utilities for tmux session management

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::errno::Errno;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::sys::signal::{kill, Signal};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use nix::unistd::Pid;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
pub(crate) fn validate_recovery_file(file: &std::fs::File) -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::validate_recovery_file(file)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        anyhow::bail!("Ownership recovery is unavailable on this platform")
    }
}

/// Leaves `file` open as descriptor `target` in `command`'s child, rewound for its reader.
pub fn inherit_file_at_fd(
    command: &mut std::process::Command,
    file: std::fs::File,
    target: i32,
) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::inherit_file_at_fd(command, file, target);
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (command, file, target);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Mount points visible to this process. Errors where the table is
/// unavailable on Linux; other platforms have none to list and return empty.
pub(crate) fn mount_points() -> std::io::Result<std::collections::HashSet<std::path::PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        linux::mount_points()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Default::default())
    }
}

/// Whether `name` is a TCC-protected folder directly under `home`, so opening
/// it would prompt. Always false off macOS, where no such prompt exists.
pub fn is_tcc_protected_home_dir(parent: &Path, name: &str, home: Option<&Path>) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_tcc_protected_home_dir(parent, name, home)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (parent, name, home);
        false
    }
}

/// What this process can see of a supervisor that would lose it if it forked away.
#[derive(Debug, Default)]
pub(super) struct SupervisorSignals {
    /// systemd `Type=notify` waits for readiness from its main PID.
    pub(super) notify_socket: bool,
    /// A container stops when its init exits.
    pub(super) container_init: bool,
    /// launchd sets this to a job's label. Terminal shells carry `0`, and apps
    /// opened through LaunchServices (and their terminals) an `application.` name.
    pub(super) xpc_service_name: Option<std::ffi::OsString>,
}

/// Whether reading stdin's terminal won't stop this process with SIGTTIN: it is in the
/// terminal's foreground process group. False when stdin is no terminal.
pub fn stdin_terminal_is_foreground() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::stdin_terminal_is_foreground()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        true
    }
}

/// Whether stdin has input, or its end, within `timeout`, so one read then won't block.
pub fn stdin_readable_within(timeout: std::time::Duration) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::stdin_readable_within(timeout)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = timeout;
        Ok(true)
    }
}

/// One read of whatever stdin holds, without waiting for a full line; empty at end of
/// input.
pub fn read_stdin_chunk() -> std::io::Result<Vec<u8>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::read_stdin_chunk()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        use std::io::Read;
        let mut buf = [0u8; 256];
        let read = std::io::stdin().read(&mut buf)?;
        Ok(buf[..read].to_vec())
    }
}

/// The service manager or container init that owns this process, if any, so a
/// server must stay in the foreground rather than detach from it.
pub fn supervisor() -> Option<&'static str> {
    let mut signals = platform::supervisor_signals();
    #[cfg(unix)]
    {
        signals.notify_socket = systemd::notify::requested();
    }
    supervised_by(&signals)
}

/// The inherited env [`supervisor`] reads, for a child the user started by hand that
/// must not stay in the foreground on its account.
pub const SUPERVISOR_ENV_MARKERS: &[&str] = &["NOTIFY_SOCKET", "XPC_SERVICE_NAME"];

fn supervised_by(signals: &SupervisorSignals) -> Option<&'static str> {
    let launchd_job = signals.xpc_service_name.as_deref().is_some_and(|name| {
        let name = name.to_string_lossy();
        !name.is_empty() && name != "0" && !name.starts_with("application.")
    });
    if signals.notify_socket {
        Some("NOTIFY_SOCKET is set")
    } else if signals.container_init {
        Some("it runs as PID 1")
    } else if launchd_job {
        Some("XPC_SERVICE_NAME names a launchd job")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    pub(super) fn supervisor_signals() -> super::SupervisorSignals {
        super::SupervisorSignals::default()
    }

    pub(super) fn configure_process_group(_: &mut std::process::Command) {}

    pub(super) fn kill_process_group(_: &std::process::Child) {}

    pub(super) fn terminate_process_group(_: &std::process::Child) {}

    pub(super) fn try_wait_group_status(
        child: &mut std::process::Child,
        _: Option<super::ProcessGroupCleanup>,
        on_exit: Option<&mut dyn FnMut() -> bool>,
        _: bool,
        _: Option<&tokio_util::sync::CancellationToken>,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = child.try_wait()?;
        if status.is_some() {
            if let Some(on_exit) = on_exit {
                on_exit();
            }
        }
        Ok(status)
    }
    pub(super) fn restore_environment_value(
        _: super::FrozenEnvironmentValue<String, Vec<u8>>,
    ) -> std::io::Result<std::ffi::OsString> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "frozen environments require Linux or macOS",
        ))
    }
    pub(super) fn close_frozen_payload() -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "frozen environments require Linux or macOS",
        ))
    }
    pub(super) fn exec_command(_: &mut std::process::Command) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process replacement requires Linux or macOS",
        )
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn metadata_identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    platform::metadata_identity(metadata)
}

pub fn clipboard_commands() -> impl Iterator<Item = (&'static str, &'static [&'static str])> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::clipboard_commands()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::iter::empty()
    }
}
pub(crate) fn open_read_nonblocking(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::open_read_nonblocking(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::fs::File::open(path)
    }
}

pub fn independent_terminal_output() -> std::io::Result<std::fs::File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::independent_terminal_output()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "bounded terminal output requires Linux or macOS",
        ))
    }
}

pub fn terminal_writable(file: &std::fs::File, remaining: Duration) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::terminal_writable(file, remaining)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (file, remaining);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
#[derive(Debug, thiserror::Error)]
#[error("staging filesystem acquisition cleanup is unproven: {0}")]
pub(crate) struct StagingAcquisitionUncertain(pub String);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StagingProcess {
    pub(crate) pid: u32,
    pub(crate) birth: ProcessBirthIdentity,
}

#[cfg(target_os = "linux")]
pub(crate) use linux::StagingRecoveryScope;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", deny_unknown_fields)]
pub(crate) enum StagingCustody {
    Prepared,
    LinuxPidNamespace {
        holder: StagingProcess,
        init: StagingProcess,
    },
    Uncertain,
}

pub(crate) fn prove_staging_custody_gone(
    custody: &StagingCustody,
    writers: &[StagingProcess],
    previous_boot: bool,
) -> anyhow::Result<()> {
    #[cfg(not(target_os = "linux"))]
    let _ = previous_boot;
    match custody {
        StagingCustody::Prepared if writers.is_empty() => Ok(()),
        #[cfg(target_os = "linux")]
        StagingCustody::LinuxPidNamespace { holder, init } => {
            let valid = |process: &StagingProcess| {
                process.pid > 1
                    && process.pid <= i32::MAX as u32
                    && !process.birth.boot_id.is_empty()
                    && process
                        .birth
                        .start_id
                        .strip_prefix("proc:")
                        .is_some_and(|start| start.parse::<u64>().is_ok_and(|start| start > 0))
            };
            anyhow::ensure!(
                valid(holder)
                    && valid(init)
                    && holder.pid != init.pid
                    && holder.birth.boot_id == init.birth.boot_id
                    && writers
                        .iter()
                        .all(|writer| valid(writer) && writer.birth.boot_id == init.birth.boot_id),
                "invalid staging namespace custody"
            );
            if previous_boot {
                return Ok(());
            }
            linux::prove_staging_pid_namespace_gone(holder, init, writers)
        }
        _ => anyhow::bail!("plugin staging native resource absence is unproven"),
    }
}

pub(crate) fn prove_staging_host_mount_absent(
    parent: std::os::fd::BorrowedFd<'_>,
    child: std::os::fd::BorrowedFd<'_>,
) -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::prove_staging_host_mount_absent(parent, child)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (parent, child);
        anyhow::bail!("staging mount absence unsupported on this platform")
    }
}

pub(crate) fn prove_same_mount(
    parent: std::os::fd::BorrowedFd<'_>,
    child: std::os::fd::BorrowedFd<'_>,
) -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::prove_same_mount(parent, child)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (parent, child);
        anyhow::bail!("mount identity unavailable on this platform")
    }
}

/// A private filesystem with an enforced allocation ceiling. Unsupported hosts fail closed.
pub(crate) struct StagingVolume {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inner: platform::StagingVolume,
}

impl StagingVolume {
    pub(crate) fn create(mount: &Path, limit: u64) -> anyhow::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(Self {
                inner: platform::StagingVolume::create_recorded(mount, limit, |custody| {
                    crate::plugin::install::record_staging_custody(mount, custody)
                })?,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (mount, limit);
            anyhow::bail!("strict plugin staging filesystems are unavailable on this platform")
        }
    }

    pub(crate) fn root(&self) -> &Path {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.root()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        unreachable!("unsupported platforms cannot acquire a staging volume")
    }

    pub(crate) fn limit(&self) -> u64 {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.limit()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        unreachable!("unsupported platforms cannot acquire a staging volume")
    }

    pub(crate) fn git_command(&self) -> Command {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.git_command()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        unreachable!("unsupported platforms cannot acquire a staging volume")
    }

    pub(crate) fn close(&mut self) -> anyhow::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.inner.close()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        unreachable!("unsupported platforms cannot acquire a staging volume")
    }
}

pub(crate) const LIVE_PANE_ENV_KEYS: [&str; 3] = ["TERM", "TMUX", "TMUX_PANE"];

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct NativeLaunchPayload<T, E> {
    pub argv: Vec<String>,
    pub(crate) cwd: T,
    pub environment: Vec<(E, E)>,
    /// The agent whose generation decides the deferred approval mechanism.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The selected declaration's approval contract for a deferred launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yolo: Option<aoe_plugin_api::agent_integration::AgentYoloDeclaration>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum FrozenEnvironmentValue<T, B> {
    Text(T),
    Bytes(B),
}

pub(crate) fn frozen_environment_value(
    value: &std::ffi::OsStr,
) -> FrozenEnvironmentValue<&str, &[u8]> {
    match value.to_str() {
        Some(value) => FrozenEnvironmentValue::Text(value),
        None => FrozenEnvironmentValue::Bytes(value.as_encoded_bytes()),
    }
}

#[cfg(any(test, debug_assertions))]
pub mod test_support {
    thread_local! { static EXECUTABLE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) }; }

    pub fn prepare_prime(runtime: &super::prime::PrimeRuntime) -> anyhow::Result<()> {
        runtime.prepare()
    }

    pub struct RunnerProcessGuard(super::RunnerProcessGuard);

    impl RunnerProcessGuard {
        pub fn capture(
            pid: u32,
            fingerprint: Option<super::ProcessBirthFingerprint>,
        ) -> anyhow::Result<Self> {
            super::RunnerProcessGuard::capture(pid, fingerprint).map(Self)
        }

        pub fn executing(&self) -> anyhow::Result<bool> {
            self.0.executing()
        }

        pub fn kill(&self) -> anyhow::Result<()> {
            self.0.signal(libc::SIGKILL)
        }

        pub fn suspend(&self) -> anyhow::Result<()> {
            self.0.signal(libc::SIGSTOP)
        }

        pub fn resume(&self) -> anyhow::Result<()> {
            self.0.signal(libc::SIGCONT)
        }
    }

    pub(crate) struct NativeLaunchExecutable;
    impl NativeLaunchExecutable {
        pub(crate) fn install(path: std::path::PathBuf) -> Self {
            EXECUTABLE.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some(path);
            });
            Self
        }
    }
    impl Drop for NativeLaunchExecutable {
        fn drop(&mut self) {
            EXECUTABLE.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    pub(super) fn executable() -> Option<std::path::PathBuf> {
        EXECUTABLE.with(|slot| slot.borrow().clone())
    }

    /// Re-enter one libtest case in a private, killable process. Output stays off
    /// the terminal, including OSC52 sequences emitted by clipboard tests.
    pub fn isolated_test_process(test: &str, timeout: std::time::Duration) -> bool {
        use std::process::{Command, Stdio};
        let _env = crate::session::test_support::EnvGuard::read_lock();
        const CHILD: &str = "AOE_TUI_TEST_CHILD";
        const ENTERED: &str = "AOE_TUI_TEST_ENTERED";
        if std::env::var(CHILD).as_deref() == Ok(test) {
            std::fs::write(std::env::var_os(ENTERED).expect("child entry path"), test)
                .expect("acknowledge selected test");
            return true;
        }
        let home = tempfile::tempdir().expect("private child home");
        let socket = home.path().join("tmux.sock");
        let entered = home.path().join("entered");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD, test)
            .env(ENTERED, &entered)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_CACHE_HOME", home.path())
            .env("TMPDIR", home.path())
            .env("AOE_TMUX_SOCKET", &socket)
            .env_remove("TMUX")
            .stdin(Stdio::null());
        let result = crate::process::run_with_timeout_process_group(&mut command, timeout);
        // tmux daemonizes out of the child's process group; reap its private
        // server after both normal exit and watchdog termination.
        if socket.exists() {
            let mut cleanup = Command::new("tmux");
            cleanup
                .arg("-S")
                .arg(&socket)
                .arg("kill-server")
                .stdin(Stdio::null());
            let cleanup = crate::process::run_with_timeout(&mut cleanup, timeout)
                .expect("kill private tmux server")
                .expect("private tmux cleanup timed out");
            assert!(cleanup.status.success(), "private tmux cleanup failed");
        }
        let output = result
            .expect("spawn isolated test")
            .expect("isolated test watchdog expired");
        assert!(
            output.status.success(),
            "isolated test failed: {:?}\n{:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(entered).expect("selected test did not run"),
            test
        );
        false
    }

    /// Opens a FIFO's write end once its reader is there, failing at `deadline` instead of
    /// blocking forever when the reader has gone.
    #[cfg(test)]
    #[cfg(unix)]
    pub(crate) fn open_fifo_writer(
        path: &std::path::Path,
        deadline: std::time::Instant,
    ) -> std::fs::File {
        use std::os::unix::fs::OpenOptionsExt as _;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                Ok(file) => return file,
                Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the FIFO's reader went away before it was released"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(err) => panic!("opening {}: {err}", path.display()),
            }
        }
    }
}

pub fn executable_for_native_launch() -> std::io::Result<std::path::PathBuf> {
    #[cfg(any(test, debug_assertions))]
    if let Some(executable) = test_support::executable() {
        return Ok(executable);
    }
    let executable = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    return linux::launch_executable(executable);
    #[cfg(not(target_os = "linux"))]
    Ok(executable)
}

fn read_native_launch_payload() -> anyhow::Result<(
    NativeLaunchPayload<String, FrozenEnvironmentValue<String, Vec<u8>>>,
    usize,
)> {
    use anyhow::Context;
    let file = std::fs::File::open("/dev/fd/4").context("opening native launch descriptor")?;
    let payload = serde_json::from_reader::<
        _,
        NativeLaunchPayload<String, FrozenEnvironmentValue<String, Vec<u8>>>,
    >(file);
    platform::close_frozen_payload().context("closing native launch descriptor")?;
    let payload = payload.context("reading native launch descriptor")?;
    let program_at = payload
        .argv
        .iter()
        .position(|word| {
            !word
                .split_once('=')
                .is_some_and(|(key, _)| crate::session::environment::is_valid_env_key(key))
        })
        .context("native launch program is missing")?;
    anyhow::ensure!(
        !payload.argv[program_at].is_empty(),
        "native launch program is empty"
    );
    Ok((payload, program_at))
}

#[doc(hidden)]
pub fn exec_frozen_environment() -> anyhow::Result<()> {
    let (payload, program_at) = read_native_launch_payload()?;
    let mut command = Command::new(&payload.argv[program_at]);
    command
        .args(&payload.argv[program_at + 1..])
        .current_dir(payload.cwd)
        .env_clear();
    for (key, value) in payload.environment {
        command.env(
            platform::restore_environment_value(key)?,
            platform::restore_environment_value(value)?,
        );
    }
    for key in LIVE_PANE_ENV_KEYS {
        command.env_remove(key);
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for assignment in &payload.argv[..program_at] {
        let (key, value) = assignment.split_once('=').unwrap();
        command.env(key, value);
    }
    Err(platform::exec_command(&mut command).into())
}

#[doc(hidden)]
pub fn exec_post_login_opencode_yolo() -> anyhow::Result<()> {
    use aoe_plugin_api::agent_integration::AgentYoloDeclaration;
    let (payload, program_at) = read_native_launch_payload()?;
    let mut command = Command::new(&payload.argv[program_at]);
    command
        .current_dir(payload.cwd)
        .env_clear()
        .envs(std::env::vars_os());
    for (key, value) in payload.environment {
        command.env(
            platform::restore_environment_value(key)?,
            platform::restore_environment_value(value)?,
        );
    }
    for assignment in &payload.argv[..program_at] {
        let (key, value) = assignment.split_once('=').unwrap();
        command.env(key, value);
    }
    let tool = payload
        .tool
        .as_deref()
        .filter(|tool| !tool.is_empty())
        .unwrap_or("agent");
    command.args(&payload.argv[program_at + 1..]);
    let Some(yolo) = payload.yolo.as_ref() else {
        eprintln!("{tool} has no declared approval mechanism; YOLO was not applied");
        return Err(platform::exec_command(&mut command).into());
    };
    let legacy_help_flag = yolo
        .legacy_help_flag()
        .unwrap_or(crate::agents::LEGACY_GENERATION_MARKER);
    let generation = match yolo {
        AgentYoloDeclaration::EitherGeneration { .. } => {
            crate::agents::probe_agent_generation(&command, legacy_help_flag)
        }
        _ => crate::agents::AgentGeneration::Current,
    };
    fn resolve(
        yolo: &AgentYoloDeclaration,
        generation: crate::agents::AgentGeneration,
    ) -> Option<&AgentYoloDeclaration> {
        match yolo {
            AgentYoloDeclaration::EitherGeneration {
                legacy, current, ..
            } => match generation {
                crate::agents::AgentGeneration::Legacy => resolve(legacy, generation),
                crate::agents::AgentGeneration::Current => resolve(current, generation),
                crate::agents::AgentGeneration::Unknown => None,
            },
            other => Some(other),
        }
    }
    match resolve(yolo, generation) {
        Some(AgentYoloDeclaration::Flag { flag }) => {
            command.arg(flag);
        }
        Some(AgentYoloDeclaration::Env { key, value }) => {
            command.env(key, value);
        }
        Some(AgentYoloDeclaration::Always) => {}
        Some(AgentYoloDeclaration::EitherGeneration { .. }) => {
            anyhow::bail!("unresolved approval mechanism for {tool}")
        }
        None => {
            eprintln!("{tool} --help did not establish a generation; YOLO was not applied")
        }
    }
    Err(platform::exec_command(&mut command).into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use platform::{unix_peer_pid, unix_peer_uid};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::detach_daemon_stdin;

/// Call first in `main`, before any thread starts.
pub fn prepare_to_fork() {
    #[cfg(target_os = "macos")]
    macos::prepare_to_fork();
}

/// Lower the child's scheduling and I/O priority where the OS supports it.
pub(crate) fn throttle_child(cmd: &mut std::process::Command) {
    #[cfg(target_os = "macos")]
    macos::throttle_child(cmd);
    #[cfg(not(target_os = "macos"))]
    let _ = cmd;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use platform::{codex_managed_preferences_present, HAS_CODEX_MANAGED_PREFERENCES};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) const HAS_CODEX_MANAGED_PREFERENCES: bool = true;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn codex_managed_preferences_present() -> bool {
    true
}

/// System memory + agent-count sampling for the TUI diagnostics strip.
pub mod metrics;

pub mod systemd;

/// Protocol-agnostic plumbing for supervised worker subprocesses, lifted
/// out of `src/acp/` so the future plugin host can reuse it.
pub mod worker;

/// On-disk registry of detached ACP worker subprocesses (pid, socket path,
/// build version, `stored_acp_session_id`). Colocated here with the
/// protocol-agnostic `worker` substrate it builds on, so the plugin host can
/// reuse that substrate directly. Dependency direction is one-way: consumers
/// point down to `process`, never to each other.
pub mod worker_registry;

pub mod prime;
pub mod runner;

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const PROCESS_GROUP_TERMINATION_GRACE: Duration = Duration::from_millis(250);

pub(crate) fn spawn_process_group(command: &mut Command) -> std::io::Result<Child> {
    platform::configure_process_group(command);
    command.spawn()
}

/// Exclusive unreaped direct-child custody reserves the original process group.
pub(crate) struct OwnedProcessGroup {
    child: Child,
    settled: bool,
}

impl OwnedProcessGroup {
    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            spawn_process_group(command).map(|child| Self {
                child,
                settled: false,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = command;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "owned process group custody unsupported",
            ))
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub(crate) fn exited(&self) -> std::io::Result<bool> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::child_exited_unreaped(self.id());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "owned child observation unsupported",
        ))
    }

    fn signal(&self, signal: i32) -> anyhow::Result<()> {
        self.exited()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let signal = Signal::try_from(signal)?;
            match nix::sys::signal::killpg(Pid::from_raw(i32::try_from(self.id())?), signal) {
                Ok(()) | Err(Errno::ESRCH) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("owned group signalling unsupported: {signal}")
    }

    pub fn settle(&mut self, grace: Duration) -> anyhow::Result<()> {
        self.settle_with_signal(grace, Self::signal)
    }

    fn settle_with_signal(
        &mut self,
        grace: Duration,
        mut signal: impl FnMut(&Self, i32) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use anyhow::Context;

        let settled = || -> anyhow::Result<bool> {
            Ok(self
                .exited()
                .context("could not observe original child exit")?
                && !runner_group_executing(self.id())
                    .context("could not observe original process group")?)
        };
        if settled()? {
            self.settled = true;
            return Ok(());
        }
        let term_deadline = Instant::now() + grace;
        let kill_deadline = term_deadline + Duration::from_secs(5);
        let mut signal_error = signal(self, libc::SIGTERM).err().map(|error| {
            error.context(format!(
                "could not send SIGTERM to original process group {}",
                self.id()
            ))
        });
        let mut killed = false;
        loop {
            if settled()? {
                self.settled = true;
                return Ok(());
            }
            let now = Instant::now();
            if now >= term_deadline && !killed {
                if let Err(error) = signal(self, libc::SIGKILL) {
                    if signal_error.is_none() {
                        signal_error = Some(error.context(format!(
                            "could not send SIGKILL to original process group {}",
                            self.id()
                        )));
                    }
                }
                killed = true;
            }
            if now >= kill_deadline {
                return Err(match signal_error {
                    Some(error) => error.context("owned process group termination unproven"),
                    None => anyhow::anyhow!("owned process group termination unproven"),
                });
            }
            std::thread::sleep(WAIT_POLL_INTERVAL);
        }
    }

    pub(crate) fn reap(mut self) -> std::io::Result<ExitStatus> {
        if !self.settled {
            return Err(std::io::Error::other(
                "cannot reap before original group settlement",
            ));
        }
        self.child.wait()
    }
}

/// Descendant custody borrows the unreaped child that reserves its root PID.
pub(crate) struct OwnedProcessTree<'a> {
    root: &'a OwnedProcessGroup,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    members: HashMap<u32, platform::ProcessHandle>,
}

impl<'a> OwnedProcessTree<'a> {
    pub fn capture(root: &'a OwnedProcessGroup) -> anyhow::Result<Self> {
        let mut tree = Self {
            root,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            members: HashMap::new(),
        };
        if let Err(error) = tree.refresh() {
            std::mem::forget(tree);
            return Err(error);
        }
        Ok(tree)
    }

    pub(crate) fn refresh(&mut self) -> anyhow::Result<()> {
        self.root.exited()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let root = PrimeProcessIdentity {
                pid: self.root.id(),
                start_id: String::new(),
            };
            let samples = platform::owned_process_tree_samples(self.root)?;
            let selected = prime_selection_mask(&samples, std::slice::from_ref(&root));
            // Prune after sampling so an observed replacement cannot hide behind an exited handle.
            let mut failure = None;
            self.members.retain(|_, handle| {
                if failure.is_some() {
                    return true;
                }
                match handle.physically_exited() {
                    Ok(exited) => !exited,
                    Err(error) => {
                        failure = Some(error);
                        true
                    }
                }
            });
            if let Some(error) = failure {
                return Err(error);
            }
            for (sample, selected) in samples.into_iter().zip(selected) {
                let identity = sample.identity;
                if !selected || identity.pid == root.pid || self.members.contains_key(&identity.pid)
                {
                    continue;
                }
                if let Some(handle) = platform::ProcessHandle::capture_owned(&identity, self.root)?
                {
                    self.members.insert(identity.pid, handle);
                }
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("owned descendant custody unsupported on this platform")
    }

    pub fn settle(&self, grace: Duration) -> anyhow::Result<()> {
        self.root.exited()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            settle_process_handles(
                self.members.values(),
                grace,
                platform::ProcessHandle::physically_exited,
                platform::ProcessHandle::signal_owned,
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = grace;
            anyhow::bail!("owned descendant custody unsupported on this platform")
        }
    }
}

/// Keep the owned leader unreaped until the last group signal, reserving its PID.
/// SIGKILL follows once the group settles or `grace` expires, whichever is first.
pub(crate) fn terminate_and_reap_process_group(
    child: &mut Child,
    grace: Duration,
) -> std::io::Result<()> {
    platform::terminate_process_group(child);
    let grace_deadline = Instant::now() + grace;
    while Instant::now() < grace_deadline {
        if unreaped_group_settled(child.id(), grace_deadline) {
            break;
        }
        let now = Instant::now();
        if now >= grace_deadline {
            break;
        }
        std::thread::sleep(WAIT_POLL_INTERVAL.min(grace_deadline - now));
    }
    platform::kill_process_group(child);
    // The group signal may already have stopped the child; try_wait verifies the reap below.
    _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut poll = Duration::from_millis(1);
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "terminated process group leader could not be reaped",
            ));
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
        poll = (poll * 2).min(WAIT_POLL_INTERVAL);
    }
}

/// An unobservable group counts as unsettled, so it waits out the full grace.
fn unreaped_group_settled(leader: u32, deadline: Instant) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        matches!(unix::child_exited_unreaped(leader), Ok(true))
            && matches!(
                platform::runner_group_executing_before(leader, deadline),
                Ok(false)
            )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (leader, deadline);
        false
    }
}

/// Atomically publish a directory entry without replacing an existing entry.
/// Both names are relative to retained directory descriptors; there is no
/// check-then-rename fallback on platforms without an exclusive rename syscall.
#[cfg(unix)]
pub fn rename_exclusive(
    source_dir: &std::os::fd::OwnedFd,
    source: &std::ffi::OsStr,
    destination_dir: &std::os::fd::OwnedFd,
    destination: &std::ffi::OsStr,
) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::rename_exclusive(source_dir, source, destination_dir, destination)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (source_dir, source, destination_dir, destination);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "exclusive directory publication is unsupported on this platform",
        ))
    }
}

/// Atomically exchange two existing entries, keeping the displaced inode reachable.
#[cfg(unix)]
pub(crate) fn rename_exchange(
    source_dir: &std::os::fd::OwnedFd,
    source: &std::ffi::OsStr,
    destination_dir: &std::os::fd::OwnedFd,
    destination: &std::ffi::OsStr,
) -> std::io::Result<()> {
    #[cfg(any(test, debug_assertions))]
    if let Some(errno) = EXCHANGE_ERROR.get() {
        return Err(std::io::Error::from_raw_os_error(errno));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::rename_exchange(source_dir, source, destination_dir, destination)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (source_dir, source, destination_dir, destination);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic file exchange is unsupported on this platform",
        ))
    }
}

#[cfg(unix)]
pub fn exchange_unsupported(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported
        || error.raw_os_error().is_some_and(|code| {
            [libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
        })
}

#[cfg(any(test, debug_assertions))]
thread_local! {
    pub static EXCHANGE_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// Wait for `child` to exit, killing and reaping it if it outlives `timeout`.
/// Returns `Ok(None)` when the timeout fired and the child was killed.
///
/// Only use this directly when the child's stdout/stderr are not piped (or
/// are drained elsewhere): a full pipe buffer can wedge the child before the
/// deadline. [`run_with_timeout`] handles piped output safely.
pub fn wait_with_timeout(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    wait_with_timeout_inner(child, timeout, false, None, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessGroupCleanup {
    Always,
    // Successful clipboard owners may outlive the helper that transfers their data.
    OnFailure,
}

enum WaitExit<'a> {
    Cleanup(ProcessGroupCleanup),
    Hook(&'a mut dyn FnMut() -> bool),
}

fn wait_with_timeout_inner(
    child: &mut Child,
    timeout: Duration,
    kill_process_group: bool,
    exit: Option<WaitExit<'_>>,
    cancel: Option<&CancellationToken>,
) -> std::io::Result<Option<ExitStatus>> {
    wait_with_timeout_inner_with_clock(
        child,
        timeout,
        kill_process_group,
        exit,
        cancel,
        Instant::now,
        std::thread::sleep,
    )
}

/// `WaitExit::Hook` runs once `child` has exited, before it is reaped, and says whether to kill
/// the members its group still has. `WaitExit::Cleanup` applies the status-hook cleanup policy.
///
/// Group signals require `child` to be its process-group leader.
/// Injected time keeps deadline tests independent of child scheduling.
fn wait_with_timeout_inner_with_clock(
    child: &mut Child,
    timeout: Duration,
    kill_process_group: bool,
    mut exit: Option<WaitExit<'_>>,
    cancel: Option<&CancellationToken>,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> std::io::Result<Option<ExitStatus>> {
    let mut deadline = now() + timeout;
    let termination_grace = (timeout / 4).min(PROCESS_GROUP_TERMINATION_GRACE);
    let mut terminate_at = deadline.checked_sub(termination_grace).unwrap_or(deadline);
    let mut termination_requested = false;
    let mut poll = Duration::from_millis(1);
    loop {
        if !termination_requested {
            let status = match exit.as_mut() {
                Some(WaitExit::Cleanup(cleanup)) => platform::try_wait_group_status(
                    child,
                    Some(*cleanup),
                    None,
                    kill_process_group,
                    cancel,
                )?,
                Some(WaitExit::Hook(hook)) => platform::try_wait_group_status(
                    child,
                    None,
                    Some(&mut **hook),
                    kill_process_group,
                    cancel,
                )?,
                None => child.try_wait()?,
            };
            if let Some(status) = status {
                return Ok(Some(status));
            }
        }
        let now = now();
        if !termination_requested && cancel.is_some_and(CancellationToken::is_cancelled) {
            deadline = deadline.min(now + termination_grace);
            terminate_at = now;
        }
        if kill_process_group && !termination_requested && now >= terminate_at {
            platform::terminate_process_group(child);
            termination_requested = true;
            continue;
        }
        // Cancellation may shorten the deadline but must not skip group SIGTERM.
        if now >= deadline {
            if kill_process_group {
                platform::kill_process_group(child);
            }
            match child.kill() {
                Ok(()) => {
                    if matches!(
                        exit.as_ref(),
                        Some(WaitExit::Cleanup(ProcessGroupCleanup::OnFailure))
                    ) {
                        poll_killed_status_child(child);
                    } else {
                        _ = child.wait()?;
                    }
                }
                Err(error) if child.try_wait()?.is_none() => return Err(error),
                Err(_) => {}
            }
            return Ok(None);
        }
        let wake_at = if kill_process_group && !termination_requested {
            terminate_at.min(deadline)
        } else {
            deadline
        };
        sleep(poll.min(wake_at.saturating_duration_since(now)));
        poll = (poll * 2).min(WAIT_POLL_INTERVAL);
    }
}

fn poll_killed_status_child(child: &mut Child) {
    let deadline = Instant::now() + WAIT_POLL_INTERVAL;
    while matches!(child.try_wait(), Ok(None)) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(1)));
    }
}

/// Spawn `cmd` with stdout/stderr captured through pipes and wait for it to
/// exit, killing it if it outlives `timeout`. Returns `Ok(None)` when the
/// timeout fired and the child was killed; `Err` covers spawn/wait failures.
///
/// The pipes are read while the child runs, so a full one can't wedge it. A
/// descendant that keeps them open doesn't delay the return, and gets a broken
/// pipe if it writes later: nobody would read or bound that output.
/// A stream over 64 MiB kills the child and is an `Err`, never a cut result.
/// The caller keeps control of stdin; pipe it to null when the child might
/// prompt (SSH passphrases, credential helpers).
pub fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> std::io::Result<Option<Output>> {
    run_with_timeout_inner(
        cmd,
        timeout,
        false,
        false,
        None,
        [Retain::All(OUTPUT_LIMIT); 2],
        None,
    )
}

/// [`run_with_timeout`] where `retain` says what stdout and stderr keep.
pub fn run_with_timeout_retaining(
    cmd: &mut Command,
    timeout: Duration,
    retain: [Retain; 2],
) -> std::io::Result<Option<Output>> {
    run_with_timeout_inner(cmd, timeout, false, false, None, retain, None)
}

/// [`run_with_timeout`] for output that is only shown or logged: any amount is fine, and the
/// last [`OUTPUT_TAIL`] bytes of each stream come back.
pub(crate) fn run_with_timeout_keeping_tail(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<Option<Output>> {
    run_with_timeout_inner(cmd, timeout, false, false, None, [Retain::Tail; 2], None)
}

/// [`run_with_timeout`] that also kills the child once `cancel` fires, returning `Ok(None)`.
pub fn run_until_cancelled(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<Option<Output>> {
    run_with_timeout_inner(
        cmd,
        timeout,
        false,
        false,
        Some(cancel),
        [Retain::All(OUTPUT_LIMIT); 2],
        None,
    )
}

/// [`run_with_timeout`] variant that makes the child a process-group leader
/// and kills the whole group on timeout on Linux and macOS. SIGTERM grace is
/// best-effort within the timeout, not an additional budget. Other platforms
/// bound output capture independently of descendant-owned handles and fall
/// back to killing and reaping the direct child.
pub fn run_with_timeout_process_group(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<Option<Output>> {
    platform::configure_process_group(cmd);
    run_with_timeout_inner(
        cmd,
        timeout,
        cfg!(any(target_os = "linux", target_os = "macos")),
        false,
        None,
        [Retain::All(OUTPUT_LIMIT); 2],
        None,
    )
}

/// Run a command without capturing output; cancellation terminates and reaps
/// its process group with the same bounded grace as a timeout.
pub fn run_status_with_timeout_process_group(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> std::io::Result<Option<ExitStatus>> {
    run_status_with_cleanup(cmd, timeout, cancel, ProcessGroupCleanup::Always)
}

/// Preserve a clipboard owner after successful transfer. Bound the wait after SIGKILL.
pub fn run_clipboard_transfer(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<Option<ExitStatus>> {
    run_status_with_cleanup(cmd, timeout, Some(cancel), ProcessGroupCleanup::OnFailure)
}

fn run_status_with_cleanup(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
    cleanup: ProcessGroupCleanup,
) -> std::io::Result<Option<ExitStatus>> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(None);
    }
    platform::configure_process_group(cmd);
    let mut child = cmd.spawn()?;
    let result = wait_with_timeout_inner(
        &mut child,
        timeout,
        cfg!(any(target_os = "linux", target_os = "macos")),
        Some(WaitExit::Cleanup(cleanup)),
        cancel,
    );
    #[cfg(unix)]
    if result
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
    {
        return result;
    }
    if result.is_err() {
        platform::kill_process_group(&child);
        _ = child.kill();
        poll_killed_status_child(&mut child);
    }
    if cleanup == ProcessGroupCleanup::Always && result.is_ok() {
        return result;
    }
    if !matches!(result, Ok(Some(_))) && matches!(child.try_wait(), Ok(None)) {
        // A killed child may still be in uninterruptible sleep. Shutdown must not join it.
        if let Err(error) = std::thread::Builder::new()
            .name("status-child-reaper".into())
            .spawn(move || {
                _ = child.wait();
            })
        {
            tracing::warn!(target: "process.reap", %error, "could not start status child reaper");
        }
    }
    result
}

/// [`run_with_timeout_process_group`] that also kills the group once `cancel` fires, and kills
/// the members the leader left behind when it exits. `retain` says what stdout and stderr keep.
pub fn run_owned_process_group(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
    retain: [Retain; 2],
) -> std::io::Result<Option<Output>> {
    platform::configure_process_group(cmd);
    run_with_timeout_inner(
        cmd,
        timeout,
        cfg!(any(target_os = "linux", target_os = "macos")),
        true,
        Some(cancel),
        retain,
        None,
    )
}

/// [`run_with_timeout_process_group`] that also kills the group once `cancel` fires.
pub(crate) fn run_until_cancelled_process_group(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<Option<Output>> {
    platform::configure_process_group(cmd);
    run_with_timeout_inner(
        cmd,
        timeout,
        cfg!(any(target_os = "linux", target_os = "macos")),
        false,
        Some(cancel),
        [Retain::All(OUTPUT_LIMIT); 2],
        None,
    )
}

/// [`run_until_cancelled_process_group`] for output that is only logged or searched for an error:
/// any amount is fine, and the last [`OUTPUT_TAIL`] bytes of each stream come back.
///
/// `on_output` gets each stream's bytes as they are read. It runs on the waiting thread, so it
/// must return promptly.
pub(crate) fn run_until_cancelled_process_group_keeping_tail(
    cmd: &mut Command,
    timeout: Duration,
    cancel: &CancellationToken,
    on_output: Option<&mut dyn FnMut(OutputStream, &[u8])>,
) -> std::io::Result<Option<Output>> {
    platform::configure_process_group(cmd);
    run_with_timeout_inner(
        cmd,
        timeout,
        cfg!(any(target_os = "linux", target_os = "macos")),
        false,
        Some(cancel),
        [Retain::Tail; 2],
        on_output,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputStream {
    Stdout,
    Stderr,
}

/// Most bytes one stream may hold for a caller that parses it, far above any real listing.
const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// Bytes kept of one stream for a caller that only needs its end.
const OUTPUT_TAIL: usize = 1024 * 1024;

/// Bytes read per stream on one pass while the child runs, so a fast writer can't hold off the
/// wait loop's deadline and cancel checks.
const READ_PASS_LIMIT: usize = 64 * 1024;

/// The start of every over-limit output error: which command, and the limit it passed.
pub(crate) fn printed_too_much(program: &OsStr, limit: usize) -> String {
    let name = Path::new(program).file_name().unwrap_or(program);
    let size = match (limit >> 20, limit >> 10) {
        (0, 0) => format!("{limit} bytes"),
        (0, kib) => format!("{kib} KiB"),
        (mib, _) => format!("{mib} MiB"),
    };
    format!("`{}` printed more than {size}", name.to_string_lossy())
}

/// How much of a stream its caller gets.
#[derive(Clone, Copy)]
pub enum Retain {
    /// All of it; more bytes than this is an error.
    All(usize),
    /// The first this many bytes; the rest is read and dropped.
    Head(usize),
    /// The last `OUTPUT_TAIL` bytes.
    Tail,
}

/// One stream of a child. A pipe, not a file: the child can't truncate it, and nothing can write
/// to it once the reader is gone.
struct StreamCapture {
    reader: std::io::PipeReader,
    /// Held open, so the reader never sees an end of file, which would keep waking the wait.
    writer: std::io::PipeWriter,
    kept: VecDeque<u8>,
    retain: Retain,
    /// Names the command in the over-limit error.
    program: OsString,
}

impl StreamCapture {
    fn new(retain: Retain, program: &OsStr) -> std::io::Result<Self> {
        use nix::fcntl::{fcntl, FcntlArg, OFlag};
        let (reader, writer) = std::io::pipe()?;
        // Only this end: the child gets the other one, which has to block.
        fcntl(&reader, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        Ok(Self {
            reader,
            writer,
            kept: VecDeque::new(),
            retain,
            program: program.to_owned(),
        })
    }

    /// Bytes written and not read yet.
    fn queued(&self) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd as _;
        let mut queued: libc::c_int = 0;
        // SAFETY: the descriptor is open and `queued` outlives the call.
        if unsafe { libc::ioctl(self.reader.as_raw_fd(), libc::FIONREAD, &mut queued) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(queued as usize)
    }

    /// Reads what is there, up to `pass_limit` bytes.
    fn read_available(
        &mut self,
        mut pass_limit: usize,
        mut on_output: impl FnMut(&[u8]),
    ) -> std::io::Result<()> {
        let mut buf = [0u8; 8192];
        while pass_limit > 0 {
            let want = pass_limit.min(buf.len());
            let n = match self.reader.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            on_output(&buf[..n]);
            self.kept.extend(&buf[..n]);
            match self.retain {
                Retain::All(limit) if self.kept.len() > limit => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::FileTooLarge,
                        format!(
                            "{}, so AoE stopped it and did not use its output",
                            printed_too_much(&self.program, limit)
                        ),
                    ));
                }
                Retain::All(_) => {}
                Retain::Head(limit) => self.kept.truncate(limit),
                Retain::Tail => {
                    let excess = self.kept.len().saturating_sub(OUTPUT_TAIL);
                    self.kept.drain(..excess);
                }
            }
            pass_limit -= n;
        }
        Ok(())
    }
}

/// Waits until one of `streams` has output, or for `timeout`.
fn wait_readable(streams: &[StreamCapture; 2], timeout: Duration) {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd as _;
    let mut fds = streams
        .each_ref()
        .map(|stream| PollFd::new(stream.reader.as_fd(), PollFlags::POLLIN));
    // Rounded up, so a wait under a millisecond doesn't spin.
    let millis = timeout.as_micros().div_ceil(1000);
    if poll(
        &mut fds,
        PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX),
    )
    .is_err()
    {
        std::thread::sleep(timeout);
    }
}

fn run_with_timeout_inner(
    cmd: &mut Command,
    timeout: Duration,
    kill_process_group: bool,
    cleanup_on_exit: bool,
    cancel: Option<&CancellationToken>,
    retain: [Retain; 2],
    mut on_output: Option<&mut dyn FnMut(OutputStream, &[u8])>,
) -> std::io::Result<Option<Output>> {
    let cancelled = || cancel.is_some_and(CancellationToken::is_cancelled);
    // Before any setup, so a cancelled run can't fail on it instead.
    if cancelled() {
        return Ok(None);
    }
    let streams = [
        StreamCapture::new(retain[0], cmd.get_program())?,
        StreamCapture::new(retain[1], cmd.get_program())?,
    ];
    cmd.stdout(Stdio::from(streams[0].writer.try_clone()?));
    cmd.stderr(Stdio::from(streams[1].writer.try_clone()?));
    if cancelled() {
        return Ok(None);
    }
    let mut child = cmd.spawn()?;

    let read = |[stdout, stderr]: &mut [StreamCapture; 2], limits: [usize; 2]| {
        let mut forward = |stream, bytes: &[u8]| {
            if let Some(on_output) = on_output.as_mut() {
                on_output(stream, bytes);
            }
        };
        stdout.read_available(limits[0], |bytes| forward(OutputStream::Stdout, bytes))?;
        stderr.read_available(limits[1], |bytes| forward(OutputStream::Stderr, bytes))
    };
    // Also ends a child whose capture failed, by the same path as a cancel.
    let kill = cancel.map_or_else(CancellationToken::new, CancellationToken::child_token);
    // Shared by the two callbacks, which never run at the same time.
    let state = RefCell::new((streams, read, None));
    let waited = wait_with_timeout_inner_with_clock(
        &mut child,
        timeout,
        kill_process_group,
        Some(WaitExit::Hook(&mut || {
            let (streams, read, failure) = &mut *state.borrow_mut();
            if failure.is_none() {
                // All the exited child wrote, however large its pipe is. A descendant that writes
                // on can't hold up the return.
                *failure = streams[0]
                    .queued()
                    .and_then(|stdout| Ok([stdout, streams[1].queued()?]))
                    .and_then(|queued| read(streams, queued))
                    .err();
            }
            cleanup_on_exit || failure.is_some() || kill.is_cancelled()
        })),
        Some(&kill),
        Instant::now,
        |pause| {
            let (streams, read, failure) = &mut *state.borrow_mut();
            // Reads for the whole pause, so output doesn't change how often the child is checked.
            let until = Instant::now() + pause;
            loop {
                if failure.is_none() {
                    *failure = read(streams, [READ_PASS_LIMIT; 2]).err();
                }
                let left = until.saturating_duration_since(Instant::now());
                if failure.is_some() {
                    kill.cancel();
                    std::thread::sleep(left);
                    return;
                }
                if left.is_zero() {
                    return;
                }
                wait_readable(streams, left);
            }
        },
    )?;
    let ([stdout, stderr], _, failure) = state.into_inner();
    if let Some(error) = failure {
        return if cancelled() { Ok(None) } else { Err(error) };
    }
    Ok(waited.map(|status| Output {
        status,
        stdout: stdout.kept.into(),
        stderr: stderr.kept.into(),
    }))
}

/// Reset `SIGINT`/`SIGQUIT` to their default disposition.
///
/// `SIG_IGN` (unlike a caught handler) survives `exec()` per POSIX. A
/// child spawned while `IgnoreSignalsGuard` (`src/tui/app.rs`) has
/// SIGINT/SIGQUIT ignored on aoe itself would otherwise silently inherit
/// that ignore, leaving no way for the user to Ctrl+C out of it. Call
/// this from a `pre_exec` closure (see [`reset_signals_on_exec`]) on any
/// `Command` spawned from inside that guard's window: tmux attach, the
/// editor shell-out, update helpers (brew/tar/sudo).
#[cfg(unix)]
pub fn reset_ignored_signals_before_exec() -> std::io::Result<()> {
    use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

    let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // SAFETY: called from a `pre_exec` closure, which runs in the child
    // between fork and exec where only async-signal-safe operations are
    // permitted. SIG_DFL is async-signal-safe per POSIX, the only
    // requirement for sigaction calls made outside a signal handler.
    // `io::Error::from_raw_os_error` (unlike `Error::other`, which boxes
    // its argument) builds the error without allocating, so this stays
    // safe to call between fork and exec.
    unsafe { sigaction(Signal::SIGINT, &default) }
        .map_err(|errno| std::io::Error::from_raw_os_error(errno as i32))?;
    // SAFETY: see above.
    unsafe { sigaction(Signal::SIGQUIT, &default) }
        .map_err(|errno| std::io::Error::from_raw_os_error(errno as i32))?;
    Ok(())
}

/// Wire [`reset_ignored_signals_before_exec`] into `cmd` via `pre_exec` so
/// its child doesn't inherit whatever SIGINT/SIGQUIT disposition happens
/// to be in effect on the parent at spawn time.
#[cfg(unix)]
pub fn reset_signals_on_exec(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the closure only calls `sigaction`, which is
    // async-signal-safe per POSIX, the only requirement for a `pre_exec`
    // closure running between fork and exec.
    unsafe {
        cmd.pre_exec(reset_ignored_signals_before_exec);
    }
}

/// Keeps `cmd`'s child from inheriting this process's descriptors, apart from stdio and what a
/// later `pre_exec` hands it. For children that live long.
///
/// macOS marks a new pipe close-on-exec in a second call (rust-lang/rust#95584). A child forked
/// in between holds it open, and a `spawn` on another thread that reads it blocks until that
/// child exits.
pub fn close_descriptors_on_exec(cmd: &mut Command) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unix::close_descriptors_on_exec(cmd);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = cmd;
}

/// Collect all descendant PIDs of `pid` using a pre-built parent -> children map.
/// Shared by the per-OS `collect_pid_tree` implementations, which each build the map
/// their own way (a `/proc` scan on Linux, the kernel process list on macOS).
fn collect_descendants_from_map(
    pid: u32,
    children_map: &HashMap<u32, Vec<u32>>,
    pids: &mut Vec<u32>,
) {
    collect_descendants_until(pid, children_map, None, pids);
}

/// Parent-first walk that stops at `deadline`, keeping what it found.
/// False when the deadline cut it short.
fn collect_descendants_until(
    pid: u32,
    children_map: &HashMap<u32, Vec<u32>>,
    deadline: Option<Instant>,
    pids: &mut Vec<u32>,
) -> bool {
    if pid == 0 {
        return true;
    }
    let mut stack = vec![pid];
    while let Some(parent) = stack.pop() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return false;
        }
        for &child in children_map.get(&parent).into_iter().flatten().rev() {
            if child == 0 {
                continue;
            }
            pids.push(child);
            stack.push(child);
        }
    }
    true
}

/// The live shell PID in the exact session’s first pane, the agent pane.
pub fn get_pane_pid(session_name: &str) -> Option<u32> {
    let pane = crate::tmux::first_pane_id(session_name)?;
    // The pane id must travel alone: `session:%id` reads as a window
    // spec and falls back to the window's active pane (tmux 3.7c). A client
    // without UTF-8 prints the tab as `_`, so the query passes `-u`.
    let output =
        crate::tmux::run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
            "display-message",
            "-t",
            &pane,
            "-p",
            "#{pane_dead}\t#{pane_pid}",
        ]))
        .ok()?;

    if !output.status.success() {
        // Guarded: hot poll path. Only formats arguments when the user has
        // enabled `process.ppid=trace` (or finer) on their filter.
        if tracing::enabled!(target: "process.ppid", tracing::Level::TRACE) {
            tracing::trace!(
                target: "process.ppid",
                session = %session_name,
                status = ?output.status,
                "display-message failed; no pane pid",
            );
        }
        return None;
    }

    let pid = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|value| value.trim().strip_prefix("0\t"))
        .and_then(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 0 && i32::try_from(*pid).is_ok());
    if tracing::enabled!(target: "process.ppid", tracing::Level::TRACE) {
        tracing::trace!(
            target: "process.ppid",
            session = %session_name,
            pid = ?pid,
            "resolved pane pid",
        );
    }
    pid
}

/// For a single pass over the process table, decide for each candidate `i`
/// whether a live process belongs to it. Every supplied signal must match:
/// an exact environment entry, a command-line substring, and/or an executable
/// argv token whose basename is exact. The three slices must have equal length.
/// Empty or absent signals never match on their own. Best-effort: an unreadable
/// process table yields all `false`.
///
/// Startup recovery uses this after losing an old tmux socket. Hook-enabled
/// agents require their exact `AOE_INSTANCE_ID=<id>` marker plus their built-in
/// executable token. This remains stable across native conversation rotation
/// while rejecting helpers that only inherited the environment. Non-hook
/// agents use the session id in the command line. The host `docker exec` argv
/// carries both forms for sandboxed sessions.
///
/// Batching keeps this to one `/proc` walk (or one `ps` fork) regardless of
/// candidate count. Callers on an async runtime must wrap it in
/// `tokio::task::spawn_blocking`.
pub fn processes_matching(
    env_needles: &[String],
    cmdline_needles: &[Option<String>],
    executable_needles: &[Vec<String>],
) -> Vec<bool> {
    debug_assert_eq!(env_needles.len(), cmdline_needles.len());
    debug_assert_eq!(env_needles.len(), executable_needles.len());
    let n = env_needles
        .len()
        .min(cmdline_needles.len())
        .min(executable_needles.len());
    if n == 0 {
        return Vec::new();
    }
    #[cfg(target_os = "linux")]
    {
        linux::processes_matching(
            &env_needles[..n],
            &cmdline_needles[..n],
            &executable_needles[..n],
        )
    }
    #[cfg(target_os = "macos")]
    {
        macos::processes_matching(
            &env_needles[..n],
            &cmdline_needles[..n],
            &executable_needles[..n],
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        vec![false; n]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PrimeProcessIdentity {
    pub pid: u32,
    pub start_id: String,
}

pub(super) struct PrimeProcessSample {
    pub identity: PrimeProcessIdentity,
    pub parent: u32,
    pub marked: bool,
}

fn prime_selection_mask(
    samples: &[PrimeProcessSample],
    known: &[PrimeProcessIdentity],
) -> Vec<bool> {
    use std::collections::HashMap;
    let known: HashMap<_, _> = known
        .iter()
        .map(|identity| (identity.pid, &identity.start_id))
        .collect();
    let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut selected = vec![false; samples.len()];
    let mut pending = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        children.entry(sample.parent).or_default().push(index);
        if sample.marked
            || known
                .get(&sample.identity.pid)
                .is_some_and(|start| **start == sample.identity.start_id)
        {
            selected[index] = true;
            pending.push(index);
        }
    }
    while let Some(index) = pending.pop() {
        if let Some(descendants) = children.get(&samples[index].identity.pid) {
            for &child in descendants {
                if !selected[child] {
                    selected[child] = true;
                    pending.push(child);
                }
            }
        }
    }
    selected
}

pub(crate) fn select_prime_processes(
    samples: Vec<PrimeProcessSample>,
    known: &[PrimeProcessIdentity],
) -> Vec<PrimeProcessIdentity> {
    let selected = prime_selection_mask(&samples, known);
    samples
        .into_iter()
        .zip(selected)
        .filter_map(|(sample, selected)| selected.then_some(sample.identity))
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn select_stable_prime_processes(
    mut samples: Vec<PrimeProcessSample>,
    known: &[PrimeProcessIdentity],
) -> anyhow::Result<Vec<PrimeProcessIdentity>> {
    let selected = prime_selection_mask(&samples, known);
    let mut index = 0;
    samples.retain(|_| {
        let keep = selected[index];
        index += 1;
        keep
    });
    let handles = samples
        .iter()
        .map(|sample| platform::ProcessHandle::capture(&sample.identity))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut index = 0;
    let mut failure = None;
    samples.retain(|_| {
        let live = match &handles[index] {
            Some(handle) => match handle.exited() {
                Ok(exited) => !exited,
                Err(error) => {
                    failure = Some(error);
                    false
                }
            },
            None => false,
        };
        index += 1;
        live
    });
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(select_prime_processes(samples, known))
}

pub(crate) fn prime_processes(
    marker: &str,
    socket: &Path,
    known: &[PrimeProcessIdentity],
) -> anyhow::Result<Vec<PrimeProcessIdentity>> {
    #[cfg(target_os = "linux")]
    {
        linux::prime_processes(marker, socket, known)
    }
    #[cfg(target_os = "macos")]
    {
        macos::prime_processes(marker, socket, known)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (marker, socket, known);
        anyhow::bail!("Prime process proof unsupported on this platform")
    }
}

pub use aoe_daemon_client::{ProcessBirthIdentity, ReservationOwner};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ProcessBirthFingerprint {
    boot: [u8; 32],
    process: [u8; 32],
}

pub fn process_birth_fingerprint(identity: &ProcessBirthIdentity) -> ProcessBirthFingerprint {
    use sha2::{Digest, Sha256};
    ProcessBirthFingerprint {
        boot: Sha256::digest(identity.boot_id.as_bytes()).into(),
        process: Sha256::digest(identity.start_id.as_bytes()).into(),
    }
}

/// A handle to one physical process incarnation, never its process group.
/// Callers must establish their own custody before sending any signal.
pub struct CapturedProcess {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    handle: platform::ProcessHandle,
}

impl CapturedProcess {
    pub fn capture(pid: u32, expected: &ProcessBirthIdentity) -> anyhow::Result<Option<Self>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if process_birth_identity(pid)?.as_ref() != Some(expected) {
                return Ok(None);
            }
            let identity = PrimeProcessIdentity {
                pid,
                start_id: expected.start_id.clone(),
            };
            let Some(handle) = platform::ProcessHandle::capture(&identity)? else {
                return Ok(None);
            };
            if process_birth_identity(pid)?.as_ref() != Some(expected) || handle.exited()? {
                return Ok(None);
            }
            Ok(Some(Self { handle }))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (pid, expected);
            anyhow::bail!("incarnation-bound process control unsupported on this platform")
        }
    }

    pub fn exited(&self) -> anyhow::Result<bool> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.handle.exited()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("incarnation-bound process control unsupported on this platform")
    }

    pub fn signal(&self, signal: i32) -> anyhow::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.handle.signal(signal)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = signal;
            anyhow::bail!("incarnation-bound process control unsupported on this platform")
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod captured_process_tests {
    use super::*;

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }

    fn waiting_child() -> ChildGuard {
        let ready = tempfile::tempdir().unwrap();
        let path = ready.path().join("ready");
        let child = Command::new("sh")
            .args(["-c", ": > \"$1\"; read -r line", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let child = ChildGuard(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < deadline, "child did not become ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    #[test]
    fn single_process_capture_refuses_another_birth() {
        let child = waiting_child();
        let pid = child.0.id();
        let birth = process_birth_identity(pid).unwrap().unwrap();
        assert!(CapturedProcess::capture(pid, &birth).unwrap().is_some());
        let mut wrong = birth.clone();
        wrong.start_id.push_str("-not-this-incarnation");
        assert!(CapturedProcess::capture(pid, &wrong).unwrap().is_none());
        let mut wrong = birth;
        wrong.boot_id.push_str("-not-this-boot");
        assert!(CapturedProcess::capture(pid, &wrong).unwrap().is_none());
    }

    #[test]
    fn single_process_handle_observes_exit_before_parent_reaps() {
        let mut child = waiting_child();
        let pid = child.0.id();
        let birth = process_birth_identity(pid).unwrap().unwrap();
        let process = CapturedProcess::capture(pid, &birth).unwrap().unwrap();
        drop(child.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !process.exited().unwrap() {
            assert!(
                Instant::now() < deadline,
                "child physical exit was not observed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Linux zombies still satisfy kill(pid, 0), but cannot own a writer.
        #[cfg(target_os = "linux")]
        assert!(nix::sys::signal::kill(Pid::from_raw(pid as i32), None).is_ok());
        child.0.wait().unwrap();
        assert!(process.exited().unwrap());
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct RunnerMembers {
    processes: Vec<(PrimeProcessIdentity, platform::ProcessHandle)>,
    active: HashMap<u32, usize>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RunnerMembers {
    fn remove(&mut self, index: usize) {
        let (identity, _) = self.processes.swap_remove(index);
        self.active.remove(&identity.pid);
        if let Some((moved, _)) = self.processes.get(index) {
            self.active.insert(moved.pid, index);
        }
    }
}

pub(crate) struct RunnerProcessGuard {
    pid: u32,
    fingerprint: Option<ProcessBirthFingerprint>,
    obsolete: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    members: parking_lot::Mutex<RunnerMembers>,
    #[cfg(target_os = "linux")]
    group_anchor: Option<platform::ProcessHandle>,
    /// Descendants captured by the first supervisor stop signal; `None` until then.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    stop: parking_lot::Mutex<Option<StopState>>,
}

/// Descendants held across the TERM and KILL calls of one supervisor teardown.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct StopState {
    descendants: Vec<Descendant>,
    reservation: Option<HandleReservation<'static>>,
    killed_at: Option<Instant>,
    kill_warned: bool,
}

/// Delay after SIGKILL before logging that a captured descendant is still alive.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const DESCENDANT_KILL_GRACE: Duration = Duration::from_secs(5);

/// Upper bound on handles kept for escaped descendants.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_DESCENDANT_HANDLES: usize = 256;
/// One deadline for the whole pre-signal descendant scan, so TERM is never delayed past it.
const DESCENDANT_CAPTURE_BUDGET: Duration = Duration::from_secs(2);

/// A captured descendant: its pid only filters who the group signal already reached; every
/// signal goes through the incarnation-bound handle.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Descendant {
    pid: u32,
    handle: platform::ProcessHandle,
    term_sent: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct DescendantKillGuard<'a> {
    descendants: &'a [Descendant],
    grace_deadline: Instant,
    armed: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for DescendantKillGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            loop {
                if self
                    .descendants
                    .iter()
                    .all(|descendant| descendant.handle.physically_exited().unwrap_or(false))
                {
                    return;
                }
                let remaining = self
                    .grace_deadline
                    .saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            for descendant in self.descendants {
                _ = descendant.handle.signal_owned(libc::SIGKILL, deadline);
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
thread_local! {
    static FAIL_SETTLE_AFTER_DESCENDANT_TERM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SETTLE_GROUP_TERM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SETTLE_TERM_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Capture handles reserved by settlements in flight, so concurrent ones share the
/// daemon-wide descriptor headroom instead of each spending all of it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
static RESERVED_HANDLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A claim on `RESERVED_HANDLES`, held until the captured handles are released.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct HandleReservation<'a> {
    granted: usize,
    pool: &'a std::sync::atomic::AtomicUsize,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<'a> HandleReservation<'a> {
    /// Up to `wanted` handles from what `budget` leaves after the claims already held.
    fn take(pool: &'a std::sync::atomic::AtomicUsize, wanted: usize, budget: usize) -> Self {
        use std::sync::atomic::Ordering::SeqCst;
        let mut granted = 0;
        _ = pool.try_update(SeqCst, SeqCst, |held| {
            granted = wanted.min(budget.saturating_sub(held));
            Some(held + granted)
        });
        Self { granted, pool }
    }

    /// Gives everything above `keep` back to the pool.
    fn shrink_to(&mut self, keep: usize) {
        let excess = self.granted.saturating_sub(keep);
        self.pool
            .fetch_sub(excess, std::sync::atomic::Ordering::SeqCst);
        self.granted -= excess;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for HandleReservation<'_> {
    fn drop(&mut self) {
        self.pool
            .fetch_sub(self.granted, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whether `pid` still sits in the runner's process group. An unreadable group reads as
/// "not in it", so the descendant is signalled directly.
#[cfg(target_os = "linux")]
fn in_runner_group(pid: u32, runner: u32) -> bool {
    i32::try_from(pid).is_ok_and(|pid| unsafe { libc::getpgid(pid) } == runner as i32)
}

/// A failed discovery is an incomplete census, not a reason to skip group settlement.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn discovery_or_incomplete(
    pid: u32,
    result: anyhow::Result<(Vec<Descendant>, bool)>,
) -> (Vec<Descendant>, bool) {
    result.unwrap_or_else(|error| {
        tracing::warn!(
            target: "process.reap",
            pid,
            "descendant discovery failed; settling the group without it: {error:#}"
        );
        (Vec::new(), true)
    })
}

impl RunnerProcessGuard {
    pub fn capture(pid: u32, fingerprint: Option<ProcessBirthFingerprint>) -> anyhow::Result<Self> {
        use sha2::{Digest, Sha256};
        anyhow::ensure!(pid != 0, "invalid runner PID");
        let obsolete_boot = if let Some(expected) = fingerprint {
            let boot =
                boot_id().ok_or_else(|| anyhow::anyhow!("current boot identity unavailable"))?;
            expected.boot != <[u8; 32]>::from(Sha256::digest(boot.as_bytes()))
        } else {
            false
        };
        let before = if obsolete_boot {
            None
        } else {
            runner_birth_identity(pid)?
        };
        let obsolete = obsolete_boot
            || before.as_ref().is_some_and(|birth| {
                Some(process_birth_fingerprint(birth)) != fingerprint && fingerprint.is_some()
            });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(target_os = "linux")]
            let group_anchor = if !obsolete {
                if let Some(birth) = &before {
                    anyhow::ensure!(fingerprint.is_some(), "runner birth identity is unattested; confirm external settlement before recovery");
                    let identity = PrimeProcessIdentity {
                        pid,
                        start_id: birth.start_id.clone(),
                    };
                    match platform::ProcessHandle::capture_group(&identity)? {
                        Some(handle) if handle.group_executing()?.is_some() => Some(handle),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let guard = Self {
                pid,
                fingerprint,
                obsolete,
                members: parking_lot::Mutex::new(RunnerMembers::default()),
                #[cfg(target_os = "linux")]
                group_anchor,
                stop: parking_lot::Mutex::new(None),
            };
            if !obsolete {
                #[cfg(target_os = "linux")]
                if guard.group_anchor.is_some() {
                    return Ok(guard);
                }
                let mut members = guard.members.lock();
                guard.refresh(&mut members)?;
            }
            Ok(guard)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (before, obsolete);
            anyhow::bail!("incarnation-bound runner control unsupported")
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn refresh(&self, members: &mut RunnerMembers) -> anyhow::Result<()> {
        let before = runner_birth_identity(self.pid)?;
        let root_attested = before
            .as_ref()
            .is_some_and(|birth| Some(process_birth_fingerprint(birth)) == self.fingerprint);
        anyhow::ensure!(
            self.fingerprint.is_some() || before.is_none(),
            "runner birth identity is unattested; confirm external settlement before recovery"
        );
        if before.is_none() {
            if let Some(index) = members.active.get(&self.pid).copied() {
                members.remove(index);
            }
        }
        for index in (0..members.processes.len()).rev() {
            if members.processes[index].1.exited()? {
                members.remove(index);
            }
        }
        let anchor = if root_attested {
            None
        } else {
            let mut anchor = None;
            for (index, (identity, handle)) in members.processes.iter().enumerate() {
                if !handle.exited()? && platform::process_group_id(identity.pid)? == Some(self.pid)
                {
                    anchor = Some(index);
                    break;
                }
            }
            anchor
        };
        if !root_attested && anchor.is_none() {
            anyhow::ensure!(
                !runner_group_has_survivor(self.pid)?,
                "runner group ownership is unattested; retain evidence until external settlement"
            );
            return Ok(());
        }
        let mut identities = runner_group_identities(self.pid)?;
        if let Some(birth) = before.as_ref().filter(|_| root_attested) {
            let root = PrimeProcessIdentity {
                pid: self.pid,
                start_id: birth.start_id.clone(),
            };
            if !identities.contains(&root) {
                identities.push(root);
            }
        }
        let mut added = Vec::new();
        for identity in identities {
            if !members
                .active
                .get(&identity.pid)
                .is_some_and(|index| members.processes[*index].0 == identity)
            {
                if let Some(handle) = platform::ProcessHandle::capture(&identity)? {
                    added.push((identity, handle));
                }
            }
        }
        let stable = if root_attested {
            let after = runner_birth_identity(self.pid)?;
            anyhow::ensure!(
                after.is_none() || after == before,
                "runner incarnation changed during group capture"
            );
            after == before
        } else if let Some(index) = anchor {
            let (identity, handle) = &members.processes[index];
            !handle.exited()? && platform::process_group_id(identity.pid)? == Some(self.pid)
        } else {
            false
        };
        if !stable {
            return Ok(());
        }
        for (identity, handle) in added {
            members.active.insert(identity.pid, members.processes.len());
            members.processes.push((identity, handle));
        }
        Ok(())
    }

    pub(crate) fn executing(&self) -> anyhow::Result<bool> {
        if self.obsolete {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if let Some(anchor) = &self.group_anchor {
            let alive = anchor
                .group_executing()?
                .ok_or_else(|| anyhow::anyhow!("kernel lost bound group signalling support"))?;
            if !alive {
                return Ok(false);
            }
            let executing = runner_group_executing(self.pid)?;
            return Ok(executing && anchor.group_executing()? == Some(true));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut members = self.members.lock();
            self.refresh(&mut members)?;
            for (_, handle) in &members.processes {
                if !handle.exited()? {
                    return Ok(true);
                }
            }
        }
        runner_group_executing(self.pid)
    }

    /// Whether the runner or a descendant captured by `signal_stop` still executes.
    pub(crate) fn stop_executing(&self) -> anyhow::Result<bool> {
        if self.executing()? {
            return Ok(true);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(state) = self.stop.lock().as_mut() {
            let pids: Vec<u32> = state
                .descendants
                .iter()
                .filter(|d| !d.handle.physically_exited().unwrap_or(false))
                .map(|d| d.pid)
                .collect();
            if !pids.is_empty() {
                if state
                    .killed_at
                    .is_some_and(|at| at.elapsed() >= DESCENDANT_KILL_GRACE)
                    && !state.kill_warned
                {
                    state.kill_warned = true;
                    tracing::warn!(
                        target: "process.reap",
                        pid = self.pid,
                        descendants = ?pids,
                        "captured descendant outlived SIGKILL"
                    );
                }
                return Ok(true);
            }
            // Keep `Some` so a retry does not rescan.
            state.descendants.clear();
            state.reservation = None;
        }
        Ok(false)
    }

    /// Snapshots the runner's descendants once; later calls and `signal_stop` reuse it.
    pub(crate) fn capture_stop(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut stop = self.stop.lock();
            if stop.is_some() {
                return;
            }
            let mut reservation = HandleReservation::take(
                &RESERVED_HANDLES,
                MAX_DESCENDANT_HANDLES,
                platform::descriptor_budget(),
            );
            let (descendants, unproven) =
                discovery_or_incomplete(self.pid, self.capture_descendants(reservation.granted));
            if unproven {
                tracing::warn!(
                    target: "process.reap",
                    pid = self.pid,
                    "some descendants could not be captured; a setsid child may survive"
                );
            }
            reservation.shrink_to(descendants.len());
            *stop = Some(StopState {
                reservation: (!descendants.is_empty()).then_some(reservation),
                descendants,
                killed_at: None,
                kill_warned: false,
            });
        }
    }

    /// Signals the runner group and the descendants captured before the first signal, so a
    /// `setsid` child dies with its runner. The group error is returned after both paths ran.
    pub(crate) fn signal_stop(&self, signal: i32) -> anyhow::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.capture_stop();
            let mut stop = self.stop.lock();
            let state = stop.as_mut().expect("initialized above");
            let mut delivered = Vec::new();
            let result = self.signal_reporting(signal, &mut delivered);
            let runner_delivered = result.is_ok() || !delivered.is_empty();
            let deadline = Instant::now() + Duration::from_secs(2);
            for descendant in &mut state.descendants {
                // A second TERM can cut short a shutdown the first one started.
                if signal == libc::SIGTERM {
                    if descendant.term_sent {
                        continue;
                    }
                    if runner_delivered && self.signal_covers(descendant.pid, &delivered) {
                        descendant.term_sent = true;
                        continue;
                    }
                }
                match descendant.handle.signal_owned(signal, deadline) {
                    Ok(()) => {
                        if signal == libc::SIGTERM {
                            descendant.term_sent = true;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: "process.reap",
                            pid = descendant.pid,
                            signal,
                            %error,
                            "could not signal captured descendant"
                        );
                    }
                }
            }
            if signal == libc::SIGKILL && state.killed_at.is_none() {
                state.killed_at = Some(Instant::now());
            }
            result
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        self.signal(signal)
    }

    pub(crate) fn signal(&self, signal: i32) -> anyhow::Result<()> {
        self.signal_reporting(signal, &mut Vec::new())
    }

    /// Signals the runner, adding to `delivered` the pids the per-process fallback reached,
    /// even if it then fails. The group path reports no per-process delivery.
    fn signal_reporting(&self, signal: i32, delivered: &mut Vec<u32>) -> anyhow::Result<()> {
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        if signal == libc::SIGTERM && FAIL_SETTLE_GROUP_TERM.replace(false) {
            anyhow::bail!("injected runner settlement group TERM failure");
        }
        if self.obsolete {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(anchor) = &self.group_anchor {
            anchor.signal_group(signal)?;
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut members = self.members.lock();
            self.refresh(&mut members)?;
            for (identity, handle) in &members.processes {
                if handle.signal_delivered(signal)? {
                    delivered.push(identity.pid);
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("incarnation-bound runner signalling unsupported: {signal}");
        Ok(())
    }

    /// Whether the group TERM already reached `pid`. The group path reports no delivery, so
    /// it counts a child still in the group; a child that leaves while handling the TERM can
    /// still get a second one. The fallback counts only pids it delivered to.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn signal_covers(&self, pid: u32, delivered: &[u32]) -> bool {
        #[cfg(target_os = "linux")]
        if self.group_anchor.is_some() {
            return in_runner_group(pid, self.pid);
        }
        delivered.contains(&pid)
    }

    /// Parent-PID descendants of the attested runner, bound to their start identity. Taken
    /// before any signal: once the group dies, a `setsid` child is reparented and no walk finds
    /// it. Best effort: a process forked after this snapshot is missed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn capture_descendants(&self, budget: usize) -> anyhow::Result<(Vec<Descendant>, bool)> {
        self.capture_descendants_excluding(std::process::id(), budget)
    }

    /// Never captures `excluded_pid` or its subtree: the Daemon can be forked under an agent
    /// by `aoe acp tail`, and stopping that Session must not signal it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn capture_descendants_excluding(
        &self,
        excluded_pid: u32,
        budget: usize,
    ) -> anyhow::Result<(Vec<Descendant>, bool)> {
        let attested = !self.obsolete
            && self.fingerprint.is_some()
            && runner_birth_identity(self.pid)?
                .is_some_and(|birth| Some(process_birth_fingerprint(&birth)) == self.fingerprint);
        if !attested {
            return Ok((Vec::new(), false));
        }
        let mut handles: Vec<Descendant> = Vec::new();
        // Each accepted PID maps to its handle; the runner (`None`) is held by its attestation.
        let mut owned: std::collections::HashMap<u32, Option<usize>> =
            std::collections::HashMap::from([(self.pid, None)]);
        let mut unproven = false;
        let deadline = Instant::now() + DESCENDANT_CAPTURE_BUDGET;
        // The walk is in parent-first order, so a parent is accepted before its children.
        let Some((tree, complete)) = platform::collect_descendant_pids(self.pid, deadline) else {
            return Ok((handles, true));
        };
        // An incomplete table still yields candidates; each passes the identity checks below.
        unproven |= !complete;
        let mut excluded = std::collections::HashSet::from([excluded_pid]);
        for pid in tree {
            if pid == self.pid || excluded.contains(&pid) {
                continue;
            }
            if platform::process_parent(pid)
                .ok()
                .flatten()
                .is_some_and(|parent| excluded.contains(&parent))
            {
                excluded.insert(pid);
                continue;
            }
            if handles.len() >= budget || Instant::now() >= deadline {
                unproven = true;
                break;
            }
            let handle = match platform::ProcessHandle::capture_descendant(pid, deadline) {
                Ok(Some(handle)) => handle,
                Ok(None) => continue,
                Err(_) => {
                    unproven = true;
                    continue;
                }
            };
            let (Ok(parent), Ok(exited)) =
                (platform::process_parent(pid), handle.physically_exited())
            else {
                unproven = true;
                continue;
            };
            if exited {
                continue;
            }
            // The edge holds only if the parent incarnation is still alive after the read: a
            // reused PID, or an orphan whose parent exited, fails it and is not signalled.
            let parent_alive = match parent.and_then(|parent| owned.get(&parent)) {
                Some(Some(index)) => handles[*index].handle.physically_exited().map(|gone| !gone),
                Some(None) => runner_birth_identity(self.pid).map(|birth| {
                    birth.is_some_and(|birth| {
                        Some(process_birth_fingerprint(&birth)) == self.fingerprint
                    })
                }),
                None => Ok(false),
            };
            match parent_alive {
                Ok(true) => {
                    owned.insert(pid, Some(handles.len()));
                    handles.push(Descendant {
                        pid,
                        handle,
                        term_sent: false,
                    });
                }
                _ => unproven = true,
            }
        }
        Ok((handles, unproven))
    }

    pub fn settle(&self, grace: Duration) -> anyhow::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let reservation = HandleReservation::take(
            &RESERVED_HANDLES,
            MAX_DESCENDANT_HANDLES,
            platform::descriptor_budget(),
        );
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (descendants, descendants_unproven) =
            discovery_or_incomplete(self.pid, self.capture_descendants(reservation.granted));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut descendant_kill_guard = DescendantKillGuard {
            descendants: &descendants,
            grace_deadline: Instant::now(),
            armed: true,
        };
        // Descendants are best effort: an error on one never skips the group's KILL escalation.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let term_covered = std::cell::RefCell::new(Vec::<bool>::new());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let signal_descendants = |signal: i32| {
            let deadline = Instant::now() + Duration::from_secs(2);
            for (index, descendant) in descendants.iter().enumerate() {
                // A second TERM can cut short a shutdown the group TERM already started.
                let covered = term_covered.borrow().get(index).copied().unwrap_or(false);
                if signal == libc::SIGTERM && covered {
                    continue;
                }
                // Exit checks below still verify the descendant after any failed signal.
                _ = descendant.handle.signal_owned(signal, deadline);
            }
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let descendants_executing = || {
            descendants
                .iter()
                .any(|descendant| !descendant.handle.physically_exited().unwrap_or(false))
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let (signal_descendants, descendants_executing) = (|_: i32| (), || false);
        let mut term_delivered = Vec::new();
        let term_result = self.signal_reporting(libc::SIGTERM, &mut term_delivered);
        // Skip the direct TERM only for descendants the signal path just reached. A failed
        // group signal reached nobody; a failed fallback may have reached some.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if term_result.is_ok() || !term_delivered.is_empty() {
            *term_covered.borrow_mut() = descendants
                .iter()
                .map(|descendant| self.signal_covers(descendant.pid, &term_delivered))
                .collect();
        }
        signal_descendants(libc::SIGTERM);
        let term_deadline = Instant::now() + grace;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            descendant_kill_guard.grace_deadline = term_deadline;
        }
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        SETTLE_TERM_DEADLINE.set(Some(term_deadline));
        term_result?;
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        if FAIL_SETTLE_AFTER_DESCENDANT_TERM.replace(false) {
            anyhow::bail!("injected runner settlement failure after descendant TERM");
        }
        let kill_deadline = term_deadline + Duration::from_secs(5);
        let mut killed = false;
        loop {
            let runner_up = self.executing()?;
            let descendants_up = descendants_executing();
            if !runner_up && !descendants_up {
                break;
            }
            let now = Instant::now();
            if now >= term_deadline && !killed {
                self.signal(libc::SIGKILL)?;
                signal_descendants(libc::SIGKILL);
                killed = true;
            }
            if now >= kill_deadline {
                anyhow::ensure!(
                    !runner_up,
                    "runner termination unproven; retained incarnation-bound ownership"
                );
                // The group is gone; failing now would send recovery to a dead runner.
                tracing::warn!(
                    target: "process.reap",
                    pid = self.pid,
                    "runner group stopped but a captured descendant outlived SIGKILL"
                );
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    descendant_kill_guard.armed = false;
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // The runner group is stopped; failing here would make the retry find a dead runner.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if descendants_unproven {
            tracing::warn!(
                target: "process.reap",
                pid = self.pid,
                "runner group stopped but some descendants could not be captured; a setsid child may survive"
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            descendant_kill_guard.armed = false;
        }
        Ok(())
    }
}

/// Observe an owned child without reaping it or releasing its process group ID.
#[cfg(unix)]
pub(crate) fn child_exited_unreaped(pid: u32) -> std::io::Result<bool> {
    unix::child_exited_unreaped(pid)
}

/// False once `pid` has exited, including while it waits unreaped as a zombie, which
/// `kill(pid, 0)` still reports as present.
pub(crate) fn process_executing(pid: u32) -> anyhow::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::process_executing(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        anyhow::bail!("process state unsupported on this platform")
    }
}

/// Whether `pid` is the process a launch record names: by the `KEY=VALUE`
/// `entry` in its environment, or where the OS hides that environment, by the
/// kernel `birth` recorded at spawn. Without a recorded birth there is no proof.
pub(crate) fn launched_process_matches(
    pid: u32,
    entry: &str,
    birth: Option<&ProcessBirthIdentity>,
) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::launched_process_matches(pid, entry, birth)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (pid, entry, birth);
        false
    }
}

/// `entry` appears among `environment`'s NUL- or whitespace-separated words.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn environment_has_entry(environment: &[u8], entry: &str) -> bool {
    let separator: fn(&u8) -> bool = if environment.contains(&0) {
        |byte| *byte == 0
    } else {
        |byte| byte.is_ascii_whitespace()
    };
    environment
        .split(separator)
        .any(|word| word == entry.as_bytes())
}

/// Judges `ps -ww -o command=` output taken with (`with`) and without `-E`.
/// Identical output means the OS withheld the environment, as macOS 15 does
/// for every other process; then only a live recorded `birth` matches. A
/// failed probe proves nothing.
#[cfg(any(target_os = "macos", test))]
fn identity_from_ps(
    with: Option<Vec<u8>>,
    without: impl FnOnce() -> Option<Vec<u8>>,
    entry: &str,
    birth: Option<&ProcessBirthIdentity>,
    birth_is_live: impl FnOnce(&ProcessBirthIdentity) -> bool,
) -> bool {
    let Some(with) = with else {
        return false;
    };
    match without() {
        None => false,
        Some(without) if without == with => birth.is_some_and(birth_is_live),
        Some(_) => environment_has_entry(&with, entry),
    }
}

pub fn process_birth_identity(pid: u32) -> anyhow::Result<Option<ProcessBirthIdentity>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Some(start_id) = platform::process_start_id(pid)? else {
            return Ok(None);
        };
        let boot_id =
            boot_id().ok_or_else(|| anyhow::anyhow!("process boot identity unavailable"))?;
        Ok(Some(ProcessBirthIdentity { boot_id, start_id }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        anyhow::bail!("process birth identity unsupported on this platform")
    }
}

fn pid_namespace() -> anyhow::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        linux::pid_namespace().map(Some)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(None)
    }
}

pub(crate) fn reservation_owner(pid: u32) -> anyhow::Result<ReservationOwner> {
    Ok(ReservationOwner {
        pid,
        birth: process_birth_identity(pid)?
            .ok_or_else(|| anyhow::anyhow!("process {pid} is gone"))?,
        pid_namespace: pid_namespace()?,
    })
}

/// True only on proof: an owner in another boot or PID namespace, or one that
/// cannot be probed, counts as running.
pub(crate) fn reservation_owner_is_gone(owner: &ReservationOwner) -> bool {
    if boot_id().as_ref() != Some(&owner.birth.boot_id)
        || !pid_namespace().is_ok_and(|namespace| namespace == owner.pid_namespace)
    {
        return false;
    }
    if !matches!(process_birth_is_live(owner.pid, &owner.birth), Ok(false)) {
        return false;
    }
    match process_birth_identity(owner.pid) {
        // `hidepid` also hides a running process of another user.
        Ok(None) => !worker::is_pid_alive(owner.pid),
        // The PID was reused, or the owner exited and is not yet reaped.
        Ok(Some(_)) => true,
        Err(_) => false,
    }
}

pub fn process_birth_is_live(pid: u32, expected: &ProcessBirthIdentity) -> anyhow::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Some(current) = process_birth_identity(pid)? else {
            return Ok(false);
        };
        if &current != expected {
            return Ok(false);
        }
        let identity = PrimeProcessIdentity {
            pid,
            start_id: current.start_id,
        };
        Ok(platform::ProcessHandle::capture(&identity)?.is_some())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (pid, expected);
        anyhow::bail!("process birth liveness unsupported on this platform")
    }
}

pub(crate) fn runner_birth_identity(pid: u32) -> anyhow::Result<Option<ProcessBirthIdentity>> {
    let birth = process_birth_identity(pid);
    #[cfg(target_os = "macos")]
    if birth.is_err() && platform::foreign_runner_group_absent(pid)? {
        return Ok(None);
    }
    birth
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CapturedProcessTreeReceipt {
    boot_id: String,
    processes: Vec<PrimeProcessIdentity>,
}

impl CapturedProcessTreeReceipt {
    pub(crate) fn boot_identity(&self) -> &str {
        &self.boot_id
    }

    pub(crate) fn root_is_current(&self) -> anyhow::Result<bool> {
        let root = self
            .processes
            .first()
            .ok_or_else(|| anyhow::anyhow!("captured tool root is missing"))?;
        Ok(process_birth_identity(root.pid)?
            .is_some_and(|birth| birth.boot_id == self.boot_id && birth.start_id == root.start_id))
    }

    pub(crate) fn validate(&self, root_pid: u32) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.boot_id.is_empty()
                && self
                    .processes
                    .first()
                    .is_some_and(|root| root.pid == root_pid)
                && self.processes.iter().all(|identity| {
                    identity.pid > 0
                        && i32::try_from(identity.pid).is_ok()
                        && !identity.start_id.is_empty()
                })
                && self.processes.iter().enumerate().all(|(index, identity)| {
                    !self.processes[..index]
                        .iter()
                        .any(|known| known.pid == identity.pid)
                }),
            "captured tool retirement identity is unavailable"
        );
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_CAPTURED_TREE_AFTER_ROOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct CapturedProcessTree {
    receipt: CapturedProcessTreeReceipt,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    handles: Vec<Option<platform::ProcessHandle>>,
}

impl CapturedProcessTree {
    pub fn capture(pid: u32) -> anyhow::Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let start_id = platform::process_start_id(pid)?
                .ok_or_else(|| anyhow::anyhow!("tool process exited before capture"))?;
            let root = PrimeProcessIdentity { pid, start_id };
            let handle = platform::ProcessHandle::capture(&root)?
                .ok_or_else(|| anyhow::anyhow!("tool process exited before capture"))?;
            let samples = platform::process_tree_samples(&root)?;
            let selected = prime_selection_mask(&samples, std::slice::from_ref(&root));
            let mut handles = vec![Some(handle)];
            let mut identities = vec![root.clone()];
            for (sample, selected) in samples.into_iter().zip(selected) {
                if selected && sample.identity != root {
                    if let Some(handle) = platform::ProcessHandle::capture(&sample.identity)? {
                        handles.push(Some(handle));
                        identities.push(sample.identity);
                    }
                }
            }
            anyhow::ensure!(
                platform::process_start_id(pid)?.as_ref() == Some(&root.start_id),
                "tool process incarnation changed during capture"
            );
            Ok(Self {
                handles,
                receipt: CapturedProcessTreeReceipt {
                    boot_id: boot_id()
                        .ok_or_else(|| anyhow::anyhow!("process boot identity unavailable"))?,
                    processes: identities,
                },
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pid;
            anyhow::bail!("incarnation-bound signalling unsupported on this platform")
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn prune_exited(&mut self) -> anyhow::Result<()> {
        for index in (1..self.handles.len()).rev() {
            let exited = match &self.handles[index] {
                Some(handle) => handle.exited()?,
                None => true,
            };
            if exited {
                self.handles.swap_remove(index);
                self.receipt.processes.swap_remove(index);
            }
        }
        Ok(())
    }

    pub(crate) fn receipt(&self) -> &CapturedProcessTreeReceipt {
        &self.receipt
    }

    pub(crate) fn resume(
        receipt: CapturedProcessTreeReceipt,
        root_pid: u32,
    ) -> anyhow::Result<Self> {
        receipt.validate(root_pid)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let current_boot = boot_id()
            .filter(|identity| !identity.is_empty())
            .ok_or_else(|| anyhow::anyhow!("process boot identity unavailable"))?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut handles = Vec::with_capacity(receipt.processes.len());
            for identity in &receipt.processes {
                handles.push(if receipt.boot_id == current_boot {
                    platform::ProcessHandle::capture(identity)?
                } else {
                    None
                });
            }
            let mut tree = Self { receipt, handles };
            tree.prune_exited()?;
            Ok(tree)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("incarnation-bound signalling unsupported on this platform")
    }

    #[cfg(all(
        any(test, debug_assertions),
        any(target_os = "linux", target_os = "macos")
    ))]
    pub fn all_exited(&self) -> anyhow::Result<bool> {
        for handle in self.handles.iter().flatten() {
            if !handle.exited()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn settle(&self, grace: Duration) -> anyhow::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            #[cfg(test)]
            if FAIL_CAPTURED_TREE_AFTER_ROOT.replace(false) {
                let root = self
                    .handles
                    .first()
                    .and_then(Option::as_ref)
                    .expect("captured root handle");
                root.signal(libc::SIGKILL)?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while !root.exited()? {
                    anyhow::ensure!(Instant::now() < deadline, "injected root exit unproven");
                    std::thread::yield_now();
                }
                anyhow::bail!("injected retirement proof failure after root exit");
            }
            settle_process_handles(
                self.handles.iter().flatten(),
                grace,
                platform::ProcessHandle::exited,
                |handle, signal, _| handle.signal(signal),
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = grace;
            anyhow::bail!("incarnation-bound signalling unsupported on this platform")
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn settle_process_handles<'a>(
    handles: impl Iterator<Item = &'a platform::ProcessHandle> + Clone,
    grace: Duration,
    exited: impl Fn(&platform::ProcessHandle) -> anyhow::Result<bool>,
    signal: impl Fn(&platform::ProcessHandle, i32, Instant) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let term_deadline = Instant::now() + grace;
    let kill_deadline = term_deadline + Duration::from_secs(5);
    for handle in handles.clone() {
        signal(handle, libc::SIGTERM, kill_deadline)?;
    }
    let mut killed = false;
    loop {
        let mut live = false;
        for handle in handles.clone() {
            live |= !exited(handle)?;
        }
        if !live {
            return Ok(());
        }
        let now = Instant::now();
        if now >= term_deadline && !killed {
            for handle in handles.clone() {
                signal(handle, libc::SIGKILL, kill_deadline)?;
            }
            killed = true;
        }
        anyhow::ensure!(now < kill_deadline, "owned process termination unproven");
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub(crate) fn fence_processes(
    identities: &[PrimeProcessIdentity],
    grace: Duration,
) -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut handles = Vec::with_capacity(identities.len());
        for identity in identities {
            if let Some(handle) = platform::ProcessHandle::capture(identity)? {
                handles.push(handle);
            }
        }
        settle_process_handles(
            handles.iter(),
            grace,
            platform::ProcessHandle::exited,
            |handle, signal, _| handle.signal(signal),
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (identities, grace);
        anyhow::bail!("incarnation-bound signalling unsupported on this platform")
    }
}

pub(crate) fn runner_group_identities(group: u32) -> anyhow::Result<Vec<PrimeProcessIdentity>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::runner_group_identities(group)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = group;
        anyhow::bail!("runner group inspection unsupported on this platform")
    }
}
pub fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::boot_id()
    }
    #[cfg(target_os = "macos")]
    {
        macos::boot_id()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Whether a locally launched container can run on this host's own kernel, so
/// the boot_id/inode mount proof in the sandbox content migration can be
/// established. Only a Linux host runs containers on its own kernel; macOS and
/// every other platform run them inside a VM whose kernel identity never
/// matches the host's, so the proof is skipped and declared mounts are trusted.
pub fn host_shares_container_kernel() -> bool {
    cfg!(target_os = "linux")
}

pub(crate) struct ProcessArguments {
    pub argv: Vec<String>,
    pub stdin_is_tty: Option<bool>,
}

pub(crate) fn foreground_arguments(shell_pid: u32) -> Vec<ProcessArguments> {
    #[cfg(target_os = "linux")]
    {
        linux::foreground_arguments(shell_pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::foreground_arguments(shell_pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = shell_pid;
        Vec::new()
    }
}

/// The structured argv of `pid` on macOS, where `ps` flattens it. Linux callers
/// read `/proc/<pid>/cmdline` directly.
pub(crate) fn process_argv(pid: u32) -> Option<Vec<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        macos::process_argv(pid)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// The parent pid and `argv[0]` of `pid`, or `None` when it cannot be read.
pub fn parent_and_argv0(pid: u32) -> Option<(u32, String)> {
    #[cfg(target_os = "linux")]
    {
        linux::parent_and_argv0(pid)
    }

    #[cfg(target_os = "macos")]
    {
        macos::parent_and_argv0(pid)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Read the controlling terminal's foreground group ID, which is its leader's PID.
/// A group can outlive its leader; callers needing a live process must verify it.
pub fn foreground_group_leader(pane_pid: u32) -> anyhow::Result<Option<u32>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::foreground_group_leader(pane_pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pane_pid;
        Ok(None)
    }
}

/// Check that the shell leads both the session and the terminal's foreground group.
pub fn shell_leads_foreground_session(pid: u32) -> anyhow::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        platform::shell_leads_foreground_session(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Ok(false)
    }
}

/// Read Linux's executable file identity, independent of the process's birth.
/// On macOS the birth identity already changes across exec.
pub(crate) fn foreground_image_identity(pid: u32) -> anyhow::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        linux::foreground_image_identity(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Ok(None)
    }
}

/// Get the foreground process group leader PID for a given shell PID
/// This finds the actual process that has the terminal foreground
pub fn get_foreground_pid(shell_pid: u32) -> Option<u32> {
    let pid = {
        #[cfg(target_os = "linux")]
        {
            linux::get_foreground_pid(shell_pid)
        }

        #[cfg(target_os = "macos")]
        {
            macos::get_foreground_pid(shell_pid)
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = shell_pid;
            None
        }
    };
    if tracing::enabled!(target: "process.ppid", tracing::Level::TRACE) {
        tracing::trace!(
            target: "process.ppid",
            shell_pid,
            foreground_pid = ?pid,
            "resolved foreground pid",
        );
    }
    pid
}

/// An acquired OS assertion that prevents user-idle system sleep while agent
/// sessions are active. The assertion is held by a subprocess whose lifetime
/// is tied to the daemon, so it releases even when the daemon exits via
/// `std::process::exit` or dies from a panic, OOM, or `kill -9` (paths where
/// no `Drop` runs): the child terminates itself once the daemon is gone (macOS
/// `caffeinate -w <daemon_pid>` watches the daemon PID; the Linux `cat` sees
/// EOF on the stdin pipe the daemon held), and init then reaps it. The
/// `server` status loop is the only consumer.
pub trait SleepInhibit: Send {
    /// Acquire the assertion by spawning and retaining the backing child.
    fn acquire(&mut self) -> anyhow::Result<()>;
    /// Release the assertion, terminating the backing child.
    fn release(&mut self);
    /// Whether the reconciler should treat the assertion as still held and skip
    /// respawning. True while the backing child is alive, and when respawning
    /// would be futile (backend latched unavailable, or an unsupported platform).
    fn is_held_alive(&mut self) -> bool;
}

/// Build the platform sleep inhibitor: `caffeinate -i -w <daemon_pid>` on
/// macOS, `systemd-inhibit --what=idle:sleep ... cat` on Linux, and a no-op
/// on every other platform.
pub fn sleep_inhibitor() -> Box<dyn SleepInhibit> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::CaffeinateInhibitor::new())
    }

    #[cfg(target_os = "linux")]
    {
        Box::new(linux::SystemdInhibitor::new())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Box::new(NoopInhibitor)
    }
}

/// Sleep inhibitor for platforms with no supported backend: acquire and release
/// are no-ops, and `is_held_alive` reports held to avoid pointless respawns.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct NoopInhibitor;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl SleepInhibit for NoopInhibitor {
    fn acquire(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn release(&mut self) {}

    fn is_held_alive(&mut self) -> bool {
        // No backend exists on this platform, so there is nothing to respawn:
        // report held to keep the reconciler at a steady-state no-op instead of
        // rebuilding a fresh Noop every reconcile interval.
        true
    }
}

/// Latched once a sleep-inhibit backend is found unusable on this host: the
/// helper binary is missing, or it spawns but exits without taking the lock
/// (WSL2 or a container with no logind). Process-global because the reconciler
/// builds a fresh inhibitor on every reacquire, so a per-instance guard could
/// not remember across rebuilds; the backends read it to report the dead
/// backend as held, which stops the reconciler respawning a doomed child.
#[cfg(any(target_os = "linux", target_os = "macos"))]
static SLEEP_INHIBIT_UNAVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sleep_inhibit_unavailable() -> bool {
    SLEEP_INHIBIT_UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a real OS sleep-inhibit backend is still believed able to hold the
/// assertion on this host, for read-only status reporting.
/// Optimistic: `true` only means no failure has latched yet, not that the
/// backend was verified; it is never actively probed, so a host where it would
/// fail still reads `true` until a real attempt latches it. `false` once the
/// backend latches unavailable (helper binary missing, or a WSL2/container with
/// no logind), and false on platforms with only `NoopInhibitor`. The latch is
/// monotonic and never resets for the daemon's lifetime, so this stays false
/// until restart even if the missing tool is later installed.
pub fn sleep_inhibit_backend_available() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        !sleep_inhibit_unavailable()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// Latch the sleep-inhibit backend unavailable and warn exactly once. Shared
/// by the platform backends so the warn-once policy lives in one place while
/// each backend keeps only its own spawn and liveness mechanics.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn latch_sleep_inhibit_unavailable(reason: &str) {
    if !SLEEP_INHIBIT_UNAVAILABLE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(target: "process.sleep_inhibit", "{reason}");
    }
}

/// Report whether a spawned inhibitor's backing child should be treated as
/// still holding the assertion. Shared by both platform backends because the
/// exit-code discrimination is policy (like the warn-once latch), not per-OS
/// mechanics, so the two copies cannot drift; only `exit_reason` differs.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sleep_inhibit_child_held_alive(child: &mut Option<Child>, exit_reason: &str) -> bool {
    if sleep_inhibit_unavailable() {
        return true;
    }
    let Some(child) = child.as_mut() else {
        return false;
    };
    match child.try_wait() {
        Ok(None) => true,
        // A nonzero exit means the helper failed to hold the lock; death by signal is an
        // external kill, so respawn.
        Ok(Some(status)) if status.code().is_some_and(|c| c != 0) => {
            latch_sleep_inhibit_unavailable(exit_reason);
            true
        }
        _ => false,
    }
}

/// Kill a process and all its descendants: SIGTERM, then SIGKILL to survivors and to anything
/// they forked meanwhile, such as a TERM trap's child. When `pid` leads its session, as a tmux
/// pane does, every process still in that session is killed too, including ones reparented out
/// of the tree (`(cmd &)` or `nohup cmd & exit` without `setsid`).
pub fn kill_process_tree(pid: u32) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    kill_with_fallback(pid);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        // No-op on unsupported platforms, fall back to tmux kill-session only
    }
}

/// The most SIGKILL rounds after the SIGTERM pass. A killed process cannot fork, so a round
/// that finds nothing new ends the stop; a fork between a round's read and its kill needs one
/// more.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const KILL_ROUNDS: usize = 3;

/// Convert a process id to a positive `Pid`, rejecting 0 and values that would wrap negative.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn positive_pid(pid: u32) -> Option<Pid> {
    i32::try_from(pid)
        .ok()
        .filter(|&pid| pid > 0)
        .map(Pid::from_raw)
}

/// SIGTERM the tree children first, wait briefly for graceful shutdown, then SIGKILL in rounds,
/// each reading the process table again for what the survivors forked. A pid that exits and is
/// reused within the wait is walked like a survivor; nothing here can tell them apart.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn kill_with_fallback(root: u32) {
    let Some(root_pid) = positive_pid(root) else {
        return;
    };
    let first = platform::collect_pid_tree(root);
    if first.is_empty() {
        return;
    }
    // Neither Linux nor XNU reuses a pid while it is a live session's id, so a process whose
    // session is `root` is in the session `root` started.
    let session = nix::unistd::getsid(Some(root_pid))
        .ok()
        .map(|sid| sid.as_raw() as u32)
        .filter(|&sid| sid == root);
    tracing::debug!(
        target: "process.tree",
        descendants = ?first,
        session,
        "killing process tree"
    );

    for &p in first.iter().rev() {
        let Some(target) = positive_pid(p) else {
            continue;
        };
        tracing::debug!(target: "process.signal", pid = p, signal = "SIGTERM", "sending signal");
        _ = kill(target, Signal::SIGTERM);
    }

    std::thread::sleep(Duration::from_millis(100));
    #[cfg(test)]
    tree_stop_test_hook::run(root);

    let snapshot: std::collections::HashSet<u32> = first.iter().copied().collect();
    let mut walked = first;
    let mut sent = std::collections::HashSet::new();
    for _ in 0..KILL_ROUNDS {
        let members = tree_members(&walked, session, &platform::build_children_map());
        let found: Vec<u32> = members.into_iter().filter(|p| !sent.contains(p)).collect();
        if found.is_empty() {
            break;
        }
        for &p in found.iter().rev() {
            sent.insert(p);
            let Some(target) = positive_pid(p) else {
                continue;
            };
            if !process_exists(p) {
                continue;
            }
            if snapshot.contains(&p) {
                tracing::warn!(
                    target: "process.reap",
                    pid = p,
                    "pid survived SIGTERM after 100ms; sending SIGKILL"
                );
            } else {
                tracing::warn!(
                    target: "process.reap",
                    pid = p,
                    "pid joined the tree after its snapshot; sending SIGKILL"
                );
            }
            tracing::info!(target: "process.signal", pid = p, signal = "SIGKILL", "sending signal");
            _ = kill(target, Signal::SIGKILL);
        }
        walked.extend(found);
    }
}

/// The live pids among `walked`, their descendants in `children_map`, then every process in
/// `session`, parents before children.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tree_members(
    walked: &[u32],
    session: Option<u32>,
    children_map: &HashMap<u32, Vec<u32>>,
) -> Vec<u32> {
    let mut members = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &p in walked {
        if !process_exists(p) || !seen.insert(p) {
            continue;
        }
        members.push(p);
        let mut descendants = Vec::new();
        collect_descendants_from_map(p, children_map, &mut descendants);
        members.extend(descendants.into_iter().filter(|&d| seen.insert(d)));
    }
    if let Some(session) = session.filter(|&sid| positive_pid(sid).is_some()) {
        let in_session = |p: u32| {
            positive_pid(p)
                .and_then(|pid| nix::unistd::getsid(Some(pid)).ok())
                .is_some_and(|sid| sid.as_raw() as u32 == session)
        };
        let all = children_map.values().flatten().copied();
        members.extend(all.filter(|&p| in_session(p) && seen.insert(p)));
    }
    members
}

/// Test-only: runs once between a tree stop's SIGTERM wait and its first SIGKILL round, for the
/// root it was set for only.
#[cfg(test)]
pub(crate) mod tree_stop_test_hook {
    use std::collections::HashMap;
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: std::sync::Mutex<Option<HashMap<u32, Hook>>> = std::sync::Mutex::new(None);

    /// Clears the hook when dropped, run or not.
    pub(crate) struct Armed(u32);

    pub fn set(root: u32, hook: impl FnOnce() + Send + 'static) -> Armed {
        HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(root, Box::new(hook));
        Armed(root)
    }

    pub fn run(root: u32) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|hooks| hooks.remove(&root));
        if let Some(hook) = hook {
            hook();
        }
    }

    impl Drop for Armed {
        fn drop(&mut self) {
            if let Some(hooks) = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                hooks.remove(&self.0);
            }
        }
    }
}

/// Whether the group has a member that is not already exiting.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn runner_group_has_survivor(pid: u32) -> anyhow::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        linux::runner_group_executing(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::runner_group_has_survivor(pid)
    }
}

pub(crate) fn runner_group_executing(pid: u32) -> anyhow::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        linux::runner_group_executing(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos::runner_group_executing(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!("runner settlement unsupported for PID {pid}")
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn process_exists(pid: u32) -> bool {
    let Some(pid) = positive_pid(pid) else {
        return false;
    };
    match kill(pid, None) {
        Ok(()) => true,
        Err(Errno::EPERM) => true,
        Err(_) => false,
    }
}

/// Send SIGSTOP to a process and all its descendants. Used to pause
/// the agent (claude) while a mobile client is reading tmux scrollback:
/// without this, claude's continued output keeps pushing lines into
/// scrollback under the reader and shifts what they're trying to read.
///
/// Paired with [`continue_process_tree`] which sends SIGCONT. The web
/// server guarantees a SIGCONT on client disconnect so a dropped
/// connection cannot leave the pane's process permanently suspended.
pub fn stop_process_tree(pid: u32) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    signal_process_tree(pid, Signal::SIGSTOP);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
    }
}

/// Send SIGCONT to a process and all its descendants. Inverse of
/// [`stop_process_tree`]; SIGCONT to a non-stopped process is a no-op,
/// so this is safe to invoke unconditionally as cleanup.
pub fn continue_process_tree(pid: u32) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    signal_process_tree(pid, Signal::SIGCONT);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn signal_process_tree(pid: u32, signal: Signal) {
    if positive_pid(pid).is_none() {
        return;
    }
    let pids = platform::collect_pid_tree(pid);
    if pids.is_empty() {
        return;
    }

    tracing::debug!(
        target: "process.tree",
        descendants = ?pids,
        ?signal,
        "signaling process tree"
    );
    for &p in pids.iter().rev() {
        let Some(target) = positive_pid(p) else {
            continue;
        };
        if let Err(e) = kill(target, signal) {
            if e != Errno::ESRCH {
                tracing::debug!(
                    target: "process.signal",
                    pid = p,
                    ?signal,
                    error = %e,
                    "kill failed"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `settle` after a runner's setsid Perl child prints `ready`, then reports
    /// whether the child still executes. The child runs `setup` before `ready`, then `block`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn escapee_survives_settle(
        setup: &str,
        block: &str,
        settle: impl FnOnce(&RunnerProcessGuard, u32),
    ) -> bool {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        /// Kills the child through its incarnation-bound handle, so a reused PID is never hit.
        struct KillOnDrop(Option<platform::ProcessHandle>);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if let Some(handle) = &self.0 {
                    if matches!(handle.physically_exited(), Ok(false)) {
                        _ = handle
                            .signal_owned(libc::SIGKILL, Instant::now() + Duration::from_secs(2));
                    }
                }
            }
        }
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                _ = self.0.kill();
                _ = self.0.wait();
            }
        }
        let mut runner = Reap(
            Command::new("sh")
                .arg("-c")
                .arg(r#"perl -MPOSIX -e "$1" & echo $!; exec cat"#)
                .arg("sh")
                .arg(format!(
                    r#"$|=1; POSIX::setsid(); {setup} print "ready\n"; {block}"#
                ))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        // The shell prints the child's pid and the child prints `ready`, in either order.
        let stdout = runner.0.stdout.take().unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let (mut child, mut ready) = (None, false);
        // Armed as soon as the pid is read, so a readiness timeout cannot leak the child.
        let mut child_guard = None;
        while child.is_none() || !ready {
            let line = lines
                .recv_timeout(ready_deadline.saturating_duration_since(Instant::now()))
                .expect("runner output ended or timed out before ready");
            match line.trim() {
                "ready" => ready = true,
                pid => {
                    let pid = pid.parse::<u32>().unwrap();
                    child_guard = Some(KillOnDrop(
                        platform::ProcessHandle::capture_descendant(
                            pid,
                            Instant::now() + Duration::from_secs(2),
                        )
                        .ok()
                        .flatten(),
                    ));
                    child = Some(pid);
                }
            }
        }
        let child = child.unwrap();
        let _child_guard = child_guard;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let group = platform::process_group_id(child).unwrap();
            if group.is_some_and(|group| group != runner.0.id())
                && process_executing(child).unwrap()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the child never ran in its own group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // The runner's exec changes its macOS identity, so capture only after it.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let comm = Command::new("ps")
                .args(["-o", "comm=", "-p", &runner.0.id().to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&comm.stdout)
                .trim()
                .ends_with("cat")
            {
                break;
            }
            assert!(Instant::now() < deadline, "the runner never exec'd cat");
            std::thread::sleep(Duration::from_millis(10));
        }
        let birth = runner_birth_identity(runner.0.id()).unwrap().unwrap();
        let guard =
            RunnerProcessGuard::capture(runner.0.id(), Some(process_birth_fingerprint(&birth)))
                .unwrap();
        settle(&guard, child);
        process_executing(child).unwrap()
    }

    /// An exec changes macOS's audit token, which once read as the descendant exiting.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn settle_kills_a_descendant_that_execs_instead_of_dying_on_term() {
        let handler = r#"$SIG{TERM} = sub { exec "sleep", "600" };"#;
        assert!(
            !escapee_survives_settle(handler, "sleep 600", |guard, _| {
                guard.settle(Duration::from_secs(1)).unwrap();
            }),
            "a descendant that execed on TERM survived"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn settle_kills_captured_descendants_on_error() {
        for (grace, fail_group_term, expected_error) in [
            (
                Duration::ZERO,
                false,
                "injected runner settlement failure after descendant TERM",
            ),
            (
                Duration::from_millis(150),
                false,
                "injected runner settlement failure after descendant TERM",
            ),
            (
                Duration::from_millis(150),
                true,
                "injected runner settlement group TERM failure",
            ),
        ] {
            escapee_survives_settle(r#"$SIG{TERM} = "IGNORE";"#, "sleep 600", |guard, child| {
                FAIL_SETTLE_GROUP_TERM.set(fail_group_term);
                FAIL_SETTLE_AFTER_DESCENDANT_TERM.set(!fail_group_term);
                let error = guard.settle(grace).unwrap_err();
                assert_eq!(error.to_string(), expected_error);
                let term_deadline = SETTLE_TERM_DEADLINE.replace(None).unwrap();
                assert!(
                    Instant::now() >= term_deadline,
                    "failed runner settlement cut short the requested TERM grace"
                );
                let deadline = Instant::now() + Duration::from_secs(5);
                while process_executing(child).unwrap() {
                    assert!(
                        Instant::now() < deadline,
                        "captured descendant survived a failed runner settlement"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn signal_stop_delivers_direct_term_when_group_term_fails() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;

        let mut runner = Command::new("sh")
            .arg("-c")
            .arg("sleep 600 & echo $!; exec cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(runner.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let child_pid: u32 = line.trim().parse().unwrap();
        let _cleanup = KillPids(vec![runner.id(), child_pid]);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let comm = Command::new("ps")
                .args(["-o", "comm=", "-p", &runner.id().to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&comm.stdout)
                .trim()
                .ends_with("cat")
                && process_executing(child_pid).unwrap()
            {
                break;
            }
            assert!(Instant::now() < deadline, "runner or child did not start");
            std::thread::sleep(Duration::from_millis(10));
        }

        let birth = runner_birth_identity(runner.id()).unwrap().unwrap();
        let guard =
            RunnerProcessGuard::capture(runner.id(), Some(process_birth_fingerprint(&birth)))
                .unwrap();

        FAIL_SETTLE_GROUP_TERM.set(true);
        let err = guard.signal_stop(libc::SIGTERM).unwrap_err();
        assert_eq!(
            err.to_string(),
            "injected runner settlement group TERM failure"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while process_executing(child_pid).unwrap() {
            assert!(
                Instant::now() < deadline,
                "in-group captured descendant missed direct SIGTERM after group TERM failed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guard.stop.lock().as_ref().unwrap().descendants[0].term_sent,
            "delivered direct SIGTERM must record term_sent on the descendant"
        );
        _ = runner.kill();
        _ = runner.wait();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn stop_executing_stays_true_when_captured_descendant_outlives_kill_grace() {
        let survived =
            escapee_survives_settle(r#"$SIG{TERM} = "IGNORE";"#, "sleep 600", |guard, child| {
                guard.capture_stop();
                unsafe { libc::kill(guard.pid as i32, libc::SIGKILL) };
                let deadline = Instant::now() + Duration::from_secs(5);
                while guard.executing().unwrap() {
                    assert!(Instant::now() < deadline, "runner did not exit on SIGKILL");
                    std::thread::sleep(Duration::from_millis(10));
                }

                {
                    let mut stop = guard.stop.lock();
                    let state = stop.as_mut().unwrap();
                    state.killed_at =
                        Some(Instant::now() - DESCENDANT_KILL_GRACE - Duration::from_secs(1));
                }

                assert!(
                    guard.stop_executing().unwrap(),
                    "stop_executing must remain true while a captured descendant outlives SIGKILL"
                );
                assert!(
                    guard.stop.lock().as_ref().unwrap().kill_warned,
                    "stop_executing must record the warning once past DESCENDANT_KILL_GRACE"
                );
                assert!(
                    !guard.stop.lock().as_ref().unwrap().descendants.is_empty(),
                    "descendant handles must remain retained while still executing"
                );

                guard.signal_stop(libc::SIGKILL).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while process_executing(child).unwrap() {
                    assert!(
                        Instant::now() < deadline,
                        "descendant did not exit on SIGKILL"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    !guard.stop_executing().unwrap(),
                    "stop_executing must return false once the captured descendant exits"
                );
                assert!(guard.stop.lock().as_ref().unwrap().descendants.is_empty());
            });
        assert!(!survived);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_failed_descendant_discovery_is_an_incomplete_census() {
        let (handles, unproven) = discovery_or_incomplete(1, Err(anyhow::anyhow!("probe failed")));
        assert!(handles.is_empty() && unproven);
    }

    /// Kills the listed pids on drop so a failed assertion leaks nothing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct KillPids(Vec<u32>);

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Drop for KillPids {
        fn drop(&mut self) {
            for pid in &self.0 {
                unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn capture_skips_the_excluded_pid_and_its_subtree() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        // Runner children: `a` (stands in for the Daemon) with its own child `gc`, and `b`.
        let mut runner = Command::new("sh")
            .arg("-c")
            .arg(r#"sh -c "$1" sh & echo "a $!"; sleep 600 & echo "b $!"; wait"#)
            .arg("sh")
            .arg(r#"sleep 600 & echo "gc $!"; wait"#)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut cleanup = KillPids(vec![runner.id()]);
        let mut lines = BufReader::new(runner.stdout.take().unwrap()).lines();
        let mut pids = HashMap::new();
        while pids.len() < 3 {
            let line = lines.next().unwrap().unwrap();
            let (name, pid) = line.split_once(' ').unwrap();
            let pid: u32 = pid.parse().unwrap();
            cleanup.0.push(pid);
            pids.insert(name.to_string(), pid);
        }
        let birth = runner_birth_identity(runner.id()).unwrap().unwrap();
        let guard =
            RunnerProcessGuard::capture(runner.id(), Some(process_birth_fingerprint(&birth)))
                .unwrap();
        let (captured, _) = guard.capture_descendants_excluding(pids["a"], 16).unwrap();
        let captured: Vec<u32> = captured.iter().map(|d| d.pid).collect();
        assert!(captured.contains(&pids["b"]), "{captured:?}");
        assert!(!captured.contains(&pids["a"]), "{captured:?}");
        assert!(!captured.contains(&pids["gc"]), "{captured:?}");
        _ = runner.kill();
        _ = runner.wait().expect("reap test child");
    }

    #[test]
    fn supervised_by_systemd_container_init_or_a_launchd_job() {
        // (notify_socket, container_init, xpc_service_name, supervised)
        for (notify_socket, container_init, xpc, want) in [
            (false, false, None, false),
            (true, false, None, true),
            (false, true, None, true),
            (false, false, Some("com.example.aoe"), true),
            (false, false, Some("0"), false),
            (false, false, Some(""), false),
            (
                false,
                false,
                Some("application.com.googlecode.iterm2.1234"),
                false,
            ),
            (true, false, Some("0"), true),
        ] {
            let signals = SupervisorSignals {
                notify_socket,
                container_init,
                xpc_service_name: xpc.map(Into::into),
            };
            assert_eq!(supervised_by(&signals).is_some(), want, "{signals:?}");
        }
    }

    #[test]
    fn environment_entry_must_match_a_whole_word() {
        let cases: &[(&[u8], bool)] = &[
            (b"HOME=/tmp\0AOE_SERVE_INSTANCE_ID=abc\0", true),
            (b"aoe serve AOE_SERVE_INSTANCE_ID=abc", true),
            (b"AOE_SERVE_INSTANCE_ID=other\0", false),
            (b"PREFIX_AOE_SERVE_INSTANCE_ID=abc\0", false),
            (b"AOE_SERVE_INSTANCE_ID=abc-suffix", false),
        ];
        for (environment, expected) in cases {
            assert_eq!(
                environment_has_entry(environment, "AOE_SERVE_INSTANCE_ID=abc"),
                *expected,
                "{environment:?}"
            );
        }
    }

    #[test]
    fn ps_identity_needs_the_entry_or_a_live_recorded_birth() {
        let command = || Some(b"aoe serve".to_vec());
        let shown = || Some(b"aoe serve HOME=/tmp AOE_SERVE_INSTANCE_ID=abc".to_vec());
        let birth = ProcessBirthIdentity {
            boot_id: "boot".into(),
            start_id: "start".into(),
        };
        // `live` answers the birth check; `None` asserts it is never asked.
        let judge = |with, without, recorded: Option<&ProcessBirthIdentity>, live: Option<bool>| {
            identity_from_ps(
                with,
                || without,
                "AOE_SERVE_INSTANCE_ID=abc",
                recorded,
                |checked| {
                    assert_eq!(checked, &birth);
                    live.expect("birth checked")
                },
            )
        };
        let other = Some(b"aoe serve AOE_SERVE_INSTANCE_ID=other".to_vec());
        assert!(judge(shown(), command(), None, None), "shown entry");
        assert!(
            !judge(other, command(), Some(&birth), None),
            "shown other entry"
        );
        assert!(
            judge(command(), command(), Some(&birth), Some(true)),
            "hidden, live birth"
        );
        assert!(
            !judge(command(), command(), Some(&birth), Some(false)),
            "hidden, reused PID"
        );
        assert!(
            !judge(command(), command(), None, None),
            "hidden, no recorded birth"
        );
        assert!(
            !judge(None, command(), Some(&birth), None),
            "first probe failed"
        );
        assert!(
            !judge(shown(), None, Some(&birth), None),
            "comparison probe failed"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn group_cleanup_kills_a_sigterm_ignoring_descendant_after_the_grace() {
        use std::io::BufRead;

        let mut command = Command::new("sh");
        command
            .args(["-c", "trap '' TERM; sleep 30 & echo ready; wait"])
            .stdout(Stdio::piped());
        let mut child = spawn_process_group(&mut command).unwrap();
        let group = child.id();
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");

        let grace = Duration::from_millis(300);
        let started = Instant::now();
        terminate_and_reap_process_group(&mut child, grace).unwrap();
        assert!(
            started.elapsed() >= grace,
            "a descendant that ignores SIGTERM keeps the group alive for the whole grace"
        );
        // SIGKILL is only queued; the descendant exits asynchronously.
        let deadline = Instant::now() + Duration::from_secs(5);
        while runner_group_executing(group).unwrap() {
            assert!(Instant::now() < deadline, "SIGKILL must end the group");
            std::thread::sleep(WAIT_POLL_INTERVAL);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn owned_group_signal_errors_require_physical_settlement() {
        use std::io::BufRead;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        struct Original {
            group: Option<OwnedProcessGroup>,
            input: Option<std::process::ChildStdin>,
        }
        impl Drop for Original {
            fn drop(&mut self) {
                drop(self.input.take());
                if let Some(mut group) = self.group.take() {
                    if group.settle(Duration::ZERO).is_ok() {
                        _ = group.reap();
                    } else {
                        std::mem::forget(group);
                    }
                }
            }
        }

        for completes in [true, false] {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut command = Command::new("sh");
            command
                .args(["-c", "printf 'ready\\n'; IFS= read -r release; exit 0"])
                .stdin(Stdio::piped())
                .stdout(Stdio::from(OwnedFd::from(writer)))
                .stderr(Stdio::null());
            let mut original = Original {
                group: Some(OwnedProcessGroup::spawn(&mut command).unwrap()),
                input: None,
            };
            original.input = original.group.as_mut().unwrap().child.stdin.take();
            let mut ready = String::new();
            std::io::BufReader::new(reader)
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready, "ready\n");
            let Original { group, input } = &mut original;
            let group = group.as_mut().unwrap();
            let result = group.settle_with_signal(Duration::ZERO, |_, signal| {
                if completes && signal == libc::SIGKILL {
                    drop(input.take());
                }
                Err(Errno::EPERM.into())
            });
            if completes {
                result.unwrap();
                assert!(group.exited().unwrap());
                assert!(!runner_group_executing(group.id()).unwrap());
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.downcast_ref::<Errno>(), Some(&Errno::EPERM));
                assert!(!group.exited().unwrap());
                assert!(runner_group_executing(group.id()).unwrap());
            }
            drop(input.take());
            group.settle(Duration::ZERO).unwrap();
            let status = original.group.take().unwrap().reap().unwrap();
            if completes {
                assert!(status.success());
            }
        }
    }

    #[test]
    fn prime_process_selection_preserves_scope_across_pid_reuse() {
        let sample = |pid, parent, start: &str, marked| PrimeProcessSample {
            identity: PrimeProcessIdentity {
                pid,
                start_id: start.into(),
            },
            parent,
            marked,
        };
        let known = PrimeProcessIdentity {
            pid: 10,
            start_id: "proc:100".into(),
        };
        for (start, expected) in [("proc:100", vec![10, 11, 12]), ("proc:200", vec![])] {
            let selected = select_prime_processes(
                vec![
                    sample(10, 1, start, false),
                    sample(11, 10, "proc:101", false),
                    sample(12, 11, "proc:102", false),
                    sample(20, 1, "proc:103", false),
                ],
                std::slice::from_ref(&known),
            );
            assert_eq!(
                selected
                    .into_iter()
                    .map(|identity| identity.pid)
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let selected = select_prime_processes(
            vec![
                sample(10, 1, "proc:200", false),
                sample(30, 1, "proc:300", true),
                sample(31, 30, "proc:301", false),
            ],
            &[known],
        );
        assert_eq!(
            selected
                .into_iter()
                .map(|identity| identity.pid)
                .collect::<Vec<_>>(),
            [30, 31]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn captured_tree_changed_boot_is_obsolete_but_malformed_identity_is_not() {
        let current = CapturedProcessTree::capture(std::process::id()).unwrap();
        let mut receipt = current.receipt().clone();
        receipt.boot_id = format!("different-{}", receipt.boot_id);
        let obsolete = CapturedProcessTree::resume(receipt.clone(), std::process::id()).unwrap();
        assert!(obsolete.all_exited().unwrap());
        obsolete.settle(Duration::ZERO).unwrap();
        receipt.processes.push(receipt.processes[0].clone());
        assert!(CapturedProcessTree::resume(receipt, std::process::id()).is_err());
    }

    #[test]
    fn boot_id_is_stable_within_a_boot() {
        assert_eq!(boot_id(), boot_id());
        if let Some(id) = boot_id() {
            assert!(!id.is_empty());
        }
    }

    /// A live process carrying a unique marker in its argv is matched by the
    /// cmdline needle; a marker no process carries is not. Backs the #2994
    /// orphan guard's fallback signal for non-hook agents.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn processes_matching_detects_live_process_by_cmdline() {
        let marker = format!("aoe_orphan_scan_marker_{}", std::process::id());
        let absent = format!("aoe_absent_scan_marker_{}", std::process::id());

        // The marker rides as `$0`. sh waits in its own `read`, so killing it leaves no child.
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("read line")
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn marker process");

        // env slot empty, cmdline slot carries the needle. Two candidates: the
        // live marker and an absent one, testing both outcomes in one pass.
        let env = vec![String::new(), String::new()];
        let cmd = vec![Some(marker.clone()), Some(absent.clone())];

        // Poll until the child's argv is observable (spawn returns before the
        // kernel necessarily populates cmdline).
        let mut flags = vec![false, false];
        for _ in 0..100 {
            flags = processes_matching(&env, &cmd, &[Vec::new(), Vec::new()]);
            if flags[0] {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        _ = child.kill();
        _ = child.wait().expect("reap test child");

        assert!(
            flags[0],
            "a live process carrying the marker in argv must match"
        );
        assert!(!flags[1], "a marker no live process carries must not match");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn parent_and_argv0_reads_a_live_child() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Until exec completes, argv is empty or still the parent's.
        let deadline = Instant::now() + Duration::from_secs(5);
        let read = loop {
            let read = parent_and_argv0(child.id());
            if read.as_ref().is_some_and(|(_, argv0)| argv0 == "sleep")
                || Instant::now() >= deadline
            {
                break read;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        _ = child.kill();
        _ = child.wait().expect("reap test child");
        assert_eq!(read, Some((std::process::id(), "sleep".to_string())));
    }

    /// The environment signal: a live process with `AOE_INSTANCE_ID=<marker>`
    /// in its environment is matched by the anchored env needle even when the
    /// marker is absent from argv. This is the argv-rewrite-proof identity
    /// signal the #2994 guard relies on for hook-enabled agents. Linux-only:
    /// `/proc/<pid>/environ` is a stable probe; macOS `ps -E` env visibility is
    /// hardening-dependent and not asserted here.
    #[cfg(target_os = "linux")]
    #[test]
    fn processes_matching_detects_live_process_by_env_entry() {
        let marker = format!("aoe_env_marker_{}", std::process::id());

        // `sleep` keeps the process alive; the marker is only in the env, never
        // in argv, so a match must come from the environ scan.
        let key = crate::tmux::env::AOE_INSTANCE_ID_KEY;
        let mut child = Command::new("sleep")
            .arg("30")
            .env(key, &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn env-marker process");

        let env = vec![format!("{key}={marker}")];
        // A prefix of the real value must NOT match (anchored entry, not prefix).
        let env_prefix = vec![format!("{key}={}", &marker[..marker.len() - 1])];
        let cmd = vec![None];

        let mut found = false;
        let mut prefix_hit = true;
        for _ in 0..100 {
            found = processes_matching(&env, &cmd, &[Vec::new()])[0];
            prefix_hit = processes_matching(&env_prefix, &cmd, &[Vec::new()])[0];
            if found {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        _ = child.kill();
        _ = child.wait().expect("reap test child");

        assert!(found, "AOE_INSTANCE_ID in the environment must be matched");
        assert!(
            !prefix_hit,
            "a prefix of the env value must not match (anchored entry, not substring)"
        );
    }

    /// The ACP runner holds the descriptor and starts docker with a plain spawn.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn inherited_file_is_rewound_and_survives_a_plain_spawn() {
        use std::io::{Seek as _, Write as _};
        use std::os::fd::AsRawFd as _;

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"payload").unwrap();
        file.seek(std::io::SeekFrom::End(0)).unwrap();
        let mut reader = Command::new("cat");
        reader.arg("/dev/fd/9");
        close_descriptors_on_exec(&mut reader);
        inherit_file_at_fd(&mut reader, file.try_clone().unwrap(), 9).unwrap();
        assert_eq!(reader.output().unwrap().stdout, b"payload");

        // High enough that no concurrent test's descriptor is overwritten.
        const HELD: i32 = 243;
        file.seek(std::io::SeekFrom::Start(0)).unwrap();
        assert_eq!(unsafe { libc::dup2(file.as_raw_fd(), HELD) }, HELD);
        let output = Command::new("cat")
            .arg(format!("/dev/fd/{HELD}"))
            .output()
            .unwrap();
        assert_eq!(unsafe { libc::close(HELD) }, 0);
        assert_eq!(output.stdout, b"payload");
    }

    /// Restores the pre-test SIGINT/SIGQUIT disposition on drop. `#[serial]`
    /// only keeps these tests from racing each other; it does nothing to
    /// stop a mid-test `expect`/`assert!` panic from leaving process-wide
    /// signal state mutated for the rest of the test binary's run, since
    /// the harness catches per-test panics and keeps going. This guard
    /// makes that restoration unconditional.
    #[cfg(unix)]
    struct RestoreSignalsOnDrop {
        prev_sigint: Option<nix::sys::signal::SigAction>,
        prev_sigquit: Option<nix::sys::signal::SigAction>,
    }

    #[cfg(unix)]
    impl Drop for RestoreSignalsOnDrop {
        fn drop(&mut self) {
            use nix::sys::signal::{sigaction, Signal};

            if let Some(prev) = &self.prev_sigint {
                // SAFETY: sigaction is async-signal-safe and safe to call
                // from a normal (non-signal-handler) context, which is all
                // a `Drop` impl running on the test thread is.
                _ = unsafe { sigaction(Signal::SIGINT, prev) };
            }
            if let Some(prev) = &self.prev_sigquit {
                // SAFETY: see above.
                _ = unsafe { sigaction(Signal::SIGQUIT, prev) };
            }
        }
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn reset_signals_on_exec_stops_child_from_inheriting_sig_ign() {
        use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, Signal};

        let ignore = SigAction::new(
            SigHandler::SigIgn,
            SaFlags::empty(),
            nix::sys::signal::SigSet::empty(),
        );
        // SAFETY: see the test above; SIG_IGN is async-signal-safe.
        let prev_sigint = unsafe { sigaction(Signal::SIGINT, &ignore) }.expect("ignore SIGINT");
        // This test only mutates SIGINT, so there is nothing to restore
        // for SIGQUIT.
        let _restore = RestoreSignalsOnDrop {
            prev_sigint: Some(prev_sigint),
            prev_sigquit: None,
        };

        // A shell that signals itself and only then prints: if the child
        // inherits SIGINT ignored from the parent, the self-signal is a
        // no-op and the shell keeps running to print "survived". If
        // `reset_signals_on_exec` did its job, the default SIGINT action
        // (terminate) kills the shell before the echo runs.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "kill -INT $$; echo survived"]);
        reset_signals_on_exec(&mut cmd);
        let output = cmd.output().expect("spawn sh");

        assert!(
            !output.status.success(),
            "child should have been killed by its own SIGINT instead of exiting cleanly"
        );
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("survived"),
            "child should die on SIGINT before reaching the echo, not inherit the parent's ignore"
        );
    }

    /// #5995: a tree stop also kills what a TERM trap forks after the tree's snapshot: under a
    /// member that outlives the root, under the root, or reparented out of a session the root
    /// leads. A root that leads no session leaves the rest of its session alone: every such row
    /// runs beside a bystander in its own session.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_tree_stop_also_stops_what_a_terminated_member_forks() {
        use std::os::unix::process::CommandExt;
        // A trap that forks `sleep 300`, publishes its pid in `fork`, then runs `then`.
        let member = |then: &str| {
            format!(
                "trap 'sleep 300 & echo $! > fork.tmp; mv fork.tmp fork; {then}' TERM\n: > ready\n\
                 while :; do sleep 1 & wait $!; done\n"
            )
        };
        let spawns_member = "sh member.sh & echo $! > member\nwait\n".to_owned();
        let forks_itself = format!("sleep 300 & echo $! > member\n{}", member("wait"));
        // (row, the root leads its session, root script, member script)
        let rows = [
            (
                "member-forks-and-waits",
                false,
                spawns_member.clone(),
                member("wait"),
            ),
            ("root-forks-and-waits", false, forks_itself, String::new()),
            (
                "member-forks-and-exits",
                true,
                spawns_member,
                member("exit"),
            ),
        ];
        let pid_in = |dir: &Path, name: &str| -> Option<u32> {
            std::fs::read_to_string(dir.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let until = |what: &str, done: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Stopped means gone or a zombie: an orphan is reparented to PID 1, which in some
        // sandboxes never reaps, so a killed orphan can stay a zombie there.
        let stopped = |pid: u32| {
            let out = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            let stat = String::from_utf8_lossy(&out.stdout);
            stat.trim().is_empty() || stat.trim_start().starts_with('Z')
        };
        let parent_of = |pid: u32| -> Option<u32> {
            let out = Command::new("ps")
                .args(["-o", "ppid=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        };
        /// Kills the row's whole session and reaps the process the test spawned.
        struct Spawned(Child);
        impl Drop for Spawned {
            fn drop(&mut self) {
                _ = nix::sys::signal::killpg(Pid::from_raw(self.0.id() as i32), Signal::SIGKILL);
                _ = self.0.wait();
            }
        }

        for (row, leader, root_script, member_script) in rows {
            let dir = tempfile::tempdir().expect("tempdir");
            let dir = dir.path();
            std::fs::write(dir.join("root.sh"), root_script).unwrap();
            std::fs::write(dir.join("member.sh"), member_script).unwrap();
            // A root that leads no session runs inside a wrapper's own session with a bystander,
            // so no sweep can reach the test runner's session.
            let script = if leader {
                "exec sh root.sh"
            } else {
                "sh root.sh & echo $! > root\nsleep 300 & echo $! > bystander\nwait\n"
            };
            let mut command = Command::new("sh");
            command.args(["-c", script]).current_dir(dir);
            // SAFETY: setsid() is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    nix::unistd::setsid()
                        .map(drop)
                        .map_err(std::io::Error::other)
                });
            }
            let spawned = Spawned(command.spawn().expect("spawn the row's session"));
            until(&format!("{row}: the tree is ready"), &mut || {
                dir.join("ready").exists()
                    && pid_in(dir, "member").is_some()
                    && (leader || pid_in(dir, "bystander").is_some())
            });
            let root = if leader {
                spawned.0.id()
            } else {
                pid_in(dir, "root").unwrap()
            };
            let session_of = |pid: u32| nix::unistd::getsid(Some(Pid::from_raw(pid as i32))).ok();
            assert_ne!(
                session_of(root),
                nix::unistd::getsid(None).ok(),
                "{row}: isolated"
            );

            let hook_dir = dir.to_owned();
            let armed = tree_stop_test_hook::set(root, move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !hook_dir.join("fork").exists() {
                    assert!(Instant::now() < deadline, "the TERM trap forks");
                    std::thread::sleep(Duration::from_millis(5));
                }
                // The exiting member's fork must be reparented first, so only the sweep finds it.
                if leader {
                    let fork = pid_in(&hook_dir, "fork").expect("the trap's fork");
                    let member = pid_in(&hook_dir, "member").expect("the member");
                    while parent_of(fork) == Some(member) {
                        assert!(
                            Instant::now() < deadline,
                            "the trap's fork {fork} is still a child of member {member}"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            kill_process_tree(root);
            drop(armed);

            let forked = pid_in(dir, "fork").expect("the trap's fork");
            let first = pid_in(dir, "member").unwrap();
            until(
                &format!("{row}: the trap's fork {forked} is stopped"),
                &mut || stopped(forked),
            );
            until(
                &format!("{row}: the snapshot's {first} is stopped"),
                &mut || stopped(first),
            );
            if let Some(bystander) = pid_in(dir, "bystander") {
                assert!(
                    !stopped(bystander),
                    "{row}: the session's bystander is spared"
                );
            }
            drop(spawned);
        }
    }

    #[test]
    fn collect_descendants_from_map_walks_only_the_root_subtree() {
        let cases: [(&[(u32, &[u32])], &[u32]); 6] = [
            (&[], &[100]),
            (&[(100, &[101])], &[100, 101]),
            (&[(100, &[101, 102, 103])], &[100, 101, 102, 103]),
            (
                &[(100, &[101]), (101, &[102]), (102, &[103])],
                &[100, 101, 102, 103],
            ),
            (
                &[(100, &[101, 102]), (101, &[103, 104]), (102, &[105])],
                &[100, 101, 102, 103, 104, 105],
            ),
            (&[(200, &[201, 202]), (300, &[301])], &[100]),
        ];
        for (edges, expected) in cases {
            let children_map: HashMap<u32, Vec<u32>> = edges
                .iter()
                .map(|(parent, kids)| (*parent, kids.to_vec()))
                .collect();
            let mut pids = vec![100];
            collect_descendants_from_map(100, &children_map, &mut pids);
            pids.sort_unstable();
            assert_eq!(pids, expected, "{edges:?}");
        }
    }

    #[test]
    fn zero_and_out_of_range_roots_are_rejected_without_walking_or_signaling() {
        let children_map = HashMap::from([(0, vec![0, 1]), (1, vec![2]), (100, vec![0, 101])]);
        let mut from_zero = Vec::new();
        collect_descendants_from_map(0, &children_map, &mut from_zero);
        assert!(from_zero.is_empty());

        let mut from_root = vec![100];
        collect_descendants_from_map(100, &children_map, &mut from_root);
        assert_eq!(from_root, vec![100, 101]);

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let deadline = Instant::now() + Duration::from_secs(1);
            for invalid in [0, (i32::MAX as u32) + 1, u32::MAX] {
                assert!(!process_exists(invalid));
                assert!(platform::collect_pid_tree(invalid).is_empty());
                assert!(platform::collect_descendant_pids(invalid, deadline).is_none());
                assert!(tree_members(&[invalid], Some(invalid), &children_map).is_empty());

                let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = hook_ran.clone();
                let _armed = tree_stop_test_hook::set(invalid, move || {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                kill_process_tree(invalid);
                assert!(
                    !hook_ran.load(std::sync::atomic::Ordering::SeqCst),
                    "kill_process_tree({invalid}) must return before walking or signaling"
                );
                stop_process_tree(invalid);
                continue_process_tree(invalid);
            }
        }
    }

    #[cfg(unix)]
    fn assert_child_reaped(pid: u32) {
        let mut status = 0;
        let result = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        let error = std::io::Error::last_os_error().raw_os_error();
        if result == 0 {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
                libc::waitpid(pid as i32, &mut status, 0);
            }
        }
        assert_eq!(
            result, -1,
            "timeout must reap its direct child before returning"
        );
        assert_eq!(error, Some(libc::ECHILD));
    }

    #[test]
    #[cfg(unix)]
    fn run_with_timeout_kills_child_on_deadline_or_cancel() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::{net::UnixStream, process::CommandExt};
        // The cancel case's timeout: kills the child if the cancel never comes.
        const WATCHDOG: Duration = Duration::from_secs(60);

        for cancelled in [false, true] {
            let (mut pid_reader, pid_writer) = UnixStream::pair().unwrap();
            pid_reader
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // Outlives the watchdog, so only a kill ends it.
            let mut cmd = Command::new("sleep");
            cmd.arg("600");
            unsafe {
                cmd.pre_exec(move || {
                    let pid = libc::getpid().to_ne_bytes();
                    let written =
                        libc::write(pid_writer.as_raw_fd(), pid.as_ptr().cast(), pid.len());
                    if written != pid.len() as isize {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }

            let mut read_pid = move || {
                let mut pid = [0; std::mem::size_of::<libc::pid_t>()];
                pid_reader
                    .read_exact(&mut pid)
                    .expect("child must publish its PID before exec");
                libc::pid_t::from_ne_bytes(pid) as u32
            };
            let start = Instant::now();
            let (result, pid) = if cancelled {
                // Cancelled once the child runs: a token cancelled before the spawn starts nothing.
                let cancel = CancellationToken::new();
                let canceller = std::thread::spawn({
                    let cancel = cancel.clone();
                    move || {
                        let pid = read_pid();
                        cancel.cancel();
                        pid
                    }
                });
                let result = run_until_cancelled(&mut cmd, WATCHDOG, &cancel);
                (result.unwrap(), canceller.join().unwrap())
            } else {
                let result = run_with_timeout(&mut cmd, Duration::from_millis(300)).unwrap();
                (result, read_pid())
            };
            assert_child_reaped(pid);
            assert!(
                result.is_none(),
                "cancelled={cancelled}: child must be killed"
            );
            let elapsed = start.elapsed();
            if cancelled {
                assert!(elapsed < WATCHDOG, "the cancel killed it, not the watchdog");
            } else {
                assert!(
                    elapsed < Duration::from_secs(4),
                    "the deadline returns promptly, not when the child would exit"
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct ProcessGroupFixture {
        child: Child,
        group_armed: bool,
        descendant: Option<CapturedProcess>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Drop for ProcessGroupFixture {
        fn drop(&mut self) {
            if self.group_armed {
                platform::kill_process_group(&self.child);
            }
            // After reaping, only the captured descendant identity remains safe.
            if let Some(descendant) = &self.descendant {
                _ = descendant.signal(libc::SIGKILL);
            }
            _ = self.child.kill();
            _ = self.child.wait();
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn successful_status_hook_closes_its_descendants_socket() {
        use std::io::{BufRead, BufReader};
        use std::os::{fd::OwnedFd, unix::net::UnixStream};

        let directory = tempfile::tempdir().unwrap();
        let ready_pipe = directory.path().join("ready");
        let (peer, child) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"mkfifo "$1" || exit; exec 3<&0
                   (printf 'ready\n'; printf 'ready\n' > "$1"; IFS= read -r release <&3) &
                   IFS= read -r ready < "$1""#,
                "sh",
            ])
            .arg(ready_pipe)
            .stdin(Stdio::from(OwnedFd::from(child.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(child)))
            .stderr(Stdio::null());
        let status =
            run_status_with_timeout_process_group(&mut command, Duration::from_secs(5), None)
                .unwrap()
                .unwrap();
        drop(command);
        assert!(status.success());
        let mut reader = BufReader::new(peer);
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n");
        assert_eq!(
            reader.read_line(&mut String::new()).unwrap(),
            0,
            "a successful hook must close its background child's socket without release"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn status_group_preserves_only_successful_uncancelled_owner_transfers() {
        use std::io::BufRead;
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        for (name, cleanup, cancelled, exit_code, kept) in [
            (
                "hook success",
                ProcessGroupCleanup::Always,
                false,
                "0",
                false,
            ),
            (
                "clipboard success",
                ProcessGroupCleanup::OnFailure,
                false,
                "0",
                true,
            ),
            (
                "clipboard failure",
                ProcessGroupCleanup::OnFailure,
                false,
                "1",
                false,
            ),
            (
                "cancel before transfer",
                ProcessGroupCleanup::OnFailure,
                true,
                "0",
                false,
            ),
        ] {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut command = Command::new("sh");
            command.args([
                "-c",
                r#"sh -c 'trap "" TERM; printf "%s\n" "$$"; IFS= read -r release <&1' & exit "$1""#,
                "sh",
                exit_code,
            ]).stdin(Stdio::null())
                .stdout(Stdio::from(OwnedFd::from(writer)))
                .stderr(Stdio::null());
            let mut group = ProcessGroupFixture {
                child: spawn_process_group(&mut command).unwrap(),
                group_armed: true,
                descendant: None,
            };
            let mut events = std::io::BufReader::new(reader);
            let mut ready = String::new();
            events.read_line(&mut ready).unwrap();
            let pid = ready.trim().parse().unwrap();
            let birth = process_birth_identity(pid).unwrap().unwrap();
            group.descendant = CapturedProcess::capture(pid, &birth).unwrap();
            assert!(group.descendant.is_some(), "{name}");
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // SAFETY: observe this owned leader without releasing its PID.
                assert_eq!(
                    unsafe {
                        libc::waitid(
                            libc::P_PID,
                            group.child.id(),
                            &mut info,
                            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                        )
                    },
                    0
                );
                if unsafe { info.si_pid() } != 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "{name}: leader did not finish");
                std::thread::yield_now();
            }
            let cancel = CancellationToken::new();
            if cancelled {
                cancel.cancel();
            }
            let result = wait_with_timeout_inner(
                &mut group.child,
                Duration::from_secs(2),
                true,
                Some(WaitExit::Cleanup(cleanup)),
                Some(&cancel),
            );
            group.group_armed = false;
            assert_eq!(
                result.unwrap().unwrap().code(),
                Some(exit_code.parse().unwrap()),
                "{name}"
            );
            assert_child_reaped(group.child.id());
            let descendant = group.descendant.as_ref().unwrap();
            if kept {
                assert!(
                    !descendant.exited().unwrap(),
                    "{name}: clipboard owner was killed"
                );
            } else {
                while !descendant.exited().unwrap() {
                    assert!(
                        Instant::now() < deadline,
                        "{name}: descendant outlived transfer"
                    );
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Freeze logical time for real TERM acknowledgements, so OS scheduling cannot
    /// consume the grace budget whose escalation ordering is under test.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn process_group_timeout_and_cancellation_preserve_deadlines() {
        use std::cell::Cell;
        use std::io::BufRead;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let timeout = Duration::from_secs(2);
        let grace = (timeout / 4).min(PROCESS_GROUP_TERMINATION_GRACE);
        let term_at = timeout - grace;
        let tick = Duration::from_nanos(1);
        for (name, first_poll, cancel_before_poll, cancel_after_term, expect_ack) in [
            ("timeout", term_at - tick, false, false, true),
            ("early cancellation", grace, true, false, true),
            (
                "last instant cancellation",
                timeout - tick,
                true,
                false,
                false,
            ),
            ("cancellation after TERM", term_at - tick, false, true, true),
            ("poll after deadline", timeout + tick, false, false, false),
        ] {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"trap 'printf "term\n"' TERM; sh -c 'trap "" TERM; printf "%s\n" "$$"; IFS= read -r release <&1' & wait; wait"#,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::from(OwnedFd::from(writer)))
                .stderr(Stdio::null());
            let mut group = ProcessGroupFixture {
                child: spawn_process_group(&mut command).unwrap(),
                group_armed: true,
                descendant: None,
            };
            let mut events = std::io::BufReader::new(reader);
            let mut ready = String::new();
            events.read_line(&mut ready).unwrap();
            let pid = ready.trim().parse().unwrap();
            let birth = process_birth_identity(pid).unwrap().unwrap();
            group.descendant = CapturedProcess::capture(pid, &birth).unwrap();
            assert!(
                group.descendant.is_some(),
                "{name}: descendant must be owned"
            );

            let token = CancellationToken::new();
            if cancel_before_poll {
                token.cancel();
            }
            let origin = Instant::now();
            let clock = Cell::new(origin + first_poll);
            let mut initial = Some(origin);
            let expected_term = origin
                + if cancel_before_poll {
                    first_poll
                } else {
                    term_at
                };
            let expected_deadline = origin
                + if cancel_before_poll {
                    timeout.min(first_poll + grace)
                } else {
                    timeout
                };
            let mut acknowledged_at = None;
            let status_hook = cancel_before_poll || cancel_after_term;
            let result = wait_with_timeout_inner_with_clock(
                &mut group.child,
                timeout,
                true,
                status_hook.then_some(WaitExit::Cleanup(ProcessGroupCleanup::Always)),
                status_hook.then_some(&token),
                || initial.take().unwrap_or_else(|| clock.get()),
                |duration| {
                    let current = clock.get();
                    assert!(
                        current < expected_deadline && current + duration <= expected_deadline,
                        "{name}: waiting must not extend the interruption deadline"
                    );
                    if expect_ack && current >= expected_term && acknowledged_at.is_none() {
                        let mut acknowledgement = String::new();
                        events.read_line(&mut acknowledgement).unwrap();
                        assert_eq!(
                            acknowledgement, "term\n",
                            "{name}: missing TERM acknowledgement"
                        );
                        acknowledged_at = Some(current);
                        if cancel_after_term {
                            token.cancel();
                        }
                        clock.set(expected_deadline);
                    } else {
                        clock.set(current + duration);
                    }
                },
            );
            if result.is_ok() {
                group.group_armed = false;
            }
            assert!(
                result.unwrap().is_none(),
                "{name}: group must be interrupted"
            );
            assert_child_reaped(group.child.id());
            let descendant = group.descendant.as_ref().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !descendant.exited().unwrap() {
                assert!(
                    Instant::now() < deadline,
                    "{name}: descendant survived interruption"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            if expect_ack {
                assert_eq!(
                    acknowledged_at,
                    Some(expected_term),
                    "{name}: polling must not sleep past the next TERM decision"
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn run_with_timeout_does_not_wait_for_descendant_output_writer() {
        // `sleep 10` outlives the 4s assertion, so waiting for its inherited handles would fail.
        for run in [run_with_timeout, run_with_timeout_keeping_tail] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 10 & printf $!"]);

            let start = Instant::now();
            let output = run(&mut cmd, Duration::from_millis(500))
                .unwrap()
                .expect("the sh child exits quickly, so an Output is produced");
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "output capture must not wait on a descendant that still holds the handle"
            );
            assert!(output.status.success());
            let descendant = String::from_utf8(output.stdout).unwrap().parse().unwrap();
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(descendant),
                nix::sys::signal::Signal::SIGKILL,
            )
            .unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_descendant_cannot_write_output_after_the_return() {
        let root = tempfile::tempdir().unwrap();
        // Ends with `root`, so a failed run leaves nothing behind.
        let script = r#"(
            trap '' PIPE
            while [ -d "$1" ] && [ ! -e "$1/go" ]; do sleep 0.01; done
            echo late
            echo "status=$?" > "$1/status"
        ) & echo done"#;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(root.path());
        let output = run_with_timeout(&mut cmd, Duration::from_secs(30))
            .unwrap()
            .expect("the sh child exits by itself");
        assert_eq!(output.stdout, b"done\n");

        std::fs::write(root.path().join("go"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            let status = std::fs::read_to_string(root.path().join("status")).unwrap_or_default();
            if status.contains("status=") && status.ends_with('\n') {
                break status;
            }
            assert!(Instant::now() < deadline, "the descendant never wrote");
            std::thread::sleep(Duration::from_millis(10));
        };
        // Some shells also flush the failed text here, so this is not an exact match.
        assert!(!status.contains("status=0"), "the late write must fail");
    }

    #[test]
    #[cfg(unix)]
    fn captured_output_is_bounded_while_the_child_runs() {
        // Without the bound, `yes` runs into the watchdog, which is `Ok(None)`.
        let error = run_with_timeout_inner(
            &mut Command::new("yes"),
            Duration::from_secs(5),
            false,
            false,
            None,
            [Retain::All(4096); 2],
            None,
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
        assert!(error
            .to_string()
            .starts_with("`yes` printed more than 4 KiB"));
    }

    #[test]
    #[cfg(unix)]
    fn a_stream_keeps_only_what_its_caller_reads() {
        // Both streams carry far more than a pipe holds, so the child needs them read.
        let output = run_owned_process_group(
            Command::new("sh").args(["-c", "head -c 2097152 /dev/zero | tee /dev/stderr"]),
            Duration::from_secs(30),
            &CancellationToken::new(),
            [Retain::Head(0), Retain::Head(8192)],
        )
        .unwrap()
        .expect("the child exits by itself");
        assert!(output.status.success());
        assert_eq!((output.stdout.len(), output.stderr.len()), (0, 8192));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn output_over_the_limit_ends_the_group_of_a_leader_that_exits() {
        use std::io::Read;
        let (mut alive, held) = std::os::unix::net::UnixStream::pair().unwrap();
        alive
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut cmd = Command::new("sh");
        // The descendant holds descriptor 3 and none of the captured streams. The output fits the
        // smallest pipe, so the leader can exit while the read is held.
        cmd.args([
            "-c",
            "exec 3<&0; sleep 60 >/dev/null 2>&1 & printf '%s ' $$; head -c 256 /dev/zero",
        ])
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(held)));
        platform::configure_process_group(&mut cmd);
        // Holds the first read until the leader has exited, so the limit is always passed after it.
        let mut leader = None;
        let mut wait_for_exit = |_: OutputStream, bytes: &[u8]| {
            if leader.is_some() {
                return;
            }
            let text = String::from_utf8_lossy(bytes);
            let pid = text.split(' ').next().unwrap().parse().unwrap();
            leader = Some(pid);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !unix::child_exited_unreaped(pid).unwrap() {
                assert!(Instant::now() < deadline, "the leader never exited");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let error = run_with_timeout_inner(
            &mut cmd,
            Duration::from_secs(30),
            true,
            false,
            None,
            [Retain::All(64); 2],
            Some(&mut wait_for_exit),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
        drop(cmd);
        // End of file, once the last process that holds the other end is gone.
        assert_eq!(alive.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn a_child_that_truncates_its_output_keeps_an_intact_tail() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r"head -c 2097152 /dev/zero | tr '\0' x; : > /dev/stdout; printf 'error: no space left'",
        ]);
        let output = run_with_timeout_keeping_tail(&mut cmd, Duration::from_secs(30))
            .unwrap()
            .expect("the child exits by itself");
        assert_eq!(output.stdout.len(), OUTPUT_TAIL);
        assert!(!output.stdout.contains(&0));
        assert!(output.stdout.ends_with(b"xerror: no space left"));
    }
}
