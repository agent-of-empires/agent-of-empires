//! Paired terminal sessions: host (`TerminalSession`) and sandbox (`ContainerTerminalSession`).
//!
//! The two session types have nearly identical lifecycles, so the
//! implementation lives in [`PairedTerminal`] and the public types are thin
//! wrappers that fix the tmux name prefix and the log-message label.

use anyhow::{bail, Result};

use super::session::{launch_script_env, EphemeralEnvFile};
use super::utils::{append_session_setup_args, is_pane_dead, sanitize_session_name};
use super::{refresh_session_cache, CONTAINER_TERMINAL_PREFIX, TERMINAL_PREFIX};
use crate::process;
use crate::session::environment::{login_shell_command, user_shell};
use crate::util::truncate_id;

/// Classifies a paired terminal: adjusts the tmux session prefix and the
/// human-readable label used in error messages.
#[derive(Debug, Clone, Copy)]
enum TerminalKind {
    Host,
    Container,
}

impl TerminalKind {
    fn prefix(self) -> &'static str {
        match self {
            TerminalKind::Host => TERMINAL_PREFIX,
            TerminalKind::Container => CONTAINER_TERMINAL_PREFIX,
        }
    }

    fn session_kind(self) -> crate::tmux::SessionKind {
        match self {
            TerminalKind::Host => crate::tmux::SessionKind::Terminal,
            TerminalKind::Container => crate::tmux::SessionKind::ContainerTerminal,
        }
    }

    fn label(self) -> &'static str {
        match self {
            TerminalKind::Host => "terminal session",
            TerminalKind::Container => "container terminal session",
        }
    }
}

/// Pure computation of the host-terminal `-e` env pairs and the effective
/// pane command, split out so the #2608 poisoning fix is unit-testable
/// without spawning tmux. `shell` is `Some` only for host terminals; `home`
/// and `path` are the resolved (possibly empty) host values, and empty
/// entries are dropped. When no command is supplied, a host terminal
/// defaults to the resolved login shell.
fn host_pane_inputs(
    shell: Option<&str>,
    command: Option<&str>,
    home: &str,
    path: &str,
) -> (Vec<(String, String)>, Option<String>) {
    let Some(shell) = shell else {
        return (Vec::new(), command.map(str::to_string));
    };
    let mut pairs = Vec::new();
    if !home.is_empty() {
        pairs.push(("HOME".to_string(), home.to_string()));
    }
    if !path.is_empty() {
        pairs.push(("PATH".to_string(), path.to_string()));
    }
    pairs.push(("SHELL".to_string(), shell.to_string()));
    let cmd = command
        .map(str::to_string)
        .or_else(|| Some(login_shell_command(shell)));
    (pairs, cmd)
}

/// Resolve a shell name or path to an absolute path via a PATH lookup.
///
/// tmux's `default-shell` rejects a bare name ("not a suitable shell: bash"),
/// and [`user_shell`] falls back to a bare `bash` when `$SHELL` is unset (e.g.
/// an `aoe serve` daemon started from launchd/systemd). Returns an already
/// absolute, existing path unchanged, and `None` when the shell is not found
/// so the caller can skip `default-shell` rather than fail creation.
fn absolute_shell(shell: &str) -> Option<String> {
    absolute_shell_in(shell, std::env::var_os("PATH").as_deref())
}

/// [`absolute_shell`] with an explicit PATH-style lookup list, split out so the
/// unit test can resolve against a controlled directory instead of the
/// process `$PATH`. `paths` is a `$PATH`-style joined string; when it is `None`
/// no directories are searched, so a bare name will not resolve (an absolute
/// path still does).
fn absolute_shell_in(shell: &str, paths: Option<&std::ffi::OsStr>) -> Option<String> {
    // `which_in` requires a cwd; it is only used to resolve a relative shell
    // path, which bare names and absolute paths ignore.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    which::which_in(shell, paths, cwd)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Shared implementation of the paired-terminal lifecycle. Not exposed; the
/// public [`TerminalSession`] and [`ContainerTerminalSession`] wrap one of
/// these with a fixed [`TerminalKind`].
struct PairedTerminal {
    name: String,
    kind: TerminalKind,
}

impl PairedTerminal {
    fn generate_name(kind: TerminalKind, id: &str, title: &str, index: u32) -> String {
        let safe_title = sanitize_session_name(title);
        let base = format!("{}{}_{}", kind.prefix(), safe_title, truncate_id(id, 8));
        // Index 0 keeps the historical name verbatim, so existing tmux
        // sessions, URLs, and the native TUI (which only ever uses index 0)
        // are untouched. Additional web terminals get a `_t{N}` suffix.
        if index == 0 {
            base
        } else {
            format!("{base}_t{index}")
        }
    }

    /// The tail every paired-terminal name for this session id and `index`
    /// ends with. Index 0 keeps the bare `_<id8>`; later web terminals append
    /// `_t<N>`, which keeps the indices from resolving onto each other (a
    /// `_t10` name does not end with `_t1`, since the match is anchored at the
    /// very end of the name).
    fn name_suffix(id: &str, index: u32) -> String {
        let id_suffix = format!("_{}", truncate_id(id, 8));
        if index == 0 {
            id_suffix
        } else {
            format!("{id_suffix}_t{index}")
        }
    }

    /// The paired terminal to ACT on: the title-derived name normally, or the
    /// live terminal carrying this id's tail when the stored title has moved out
    /// from under it. Without this a retitled session's terminal view would
    /// spawn a fresh shell under the new name and orphan the pane the user was
    /// working in, exactly as the agent pane did before #3157.
    fn resolve_name(kind: TerminalKind, id: &str, title: &str, index: u32) -> String {
        Self::resolve_name_inner(kind, id, title, index, false)
    }

    /// [`Self::resolve_name`] restricted to the current snapshot: no refresh,
    /// so a stale snapshot yields the derived name until the background
    /// snapshot poller refreshes it. Render paths only.
    fn resolve_name_for_display(kind: TerminalKind, id: &str, title: &str, index: u32) -> String {
        Self::resolve_name_inner(kind, id, title, index, true)
    }

    fn resolve_name_inner(
        kind: TerminalKind,
        id: &str,
        title: &str,
        index: u32,
        display_only: bool,
    ) -> String {
        Self::with_name_shape(kind, id, title, index, |derived, shape| {
            if display_only {
                crate::tmux::session_name_for_display(derived, shape)
            } else {
                crate::tmux::live_session_name(derived, shape)
            }
        })
    }

    fn with_name_shape<R>(
        kind: TerminalKind,
        id: &str,
        title: &str,
        index: u32,
        resolve: impl FnOnce(&str, &crate::tmux::NameShape<'_>) -> R,
    ) -> R {
        let derived = Self::generate_name(kind, id, title, index);
        let suffix = Self::name_suffix(id, index);
        resolve(
            &derived,
            &crate::tmux::NameShape {
                prefix: kind.prefix(),
                suffix: &suffix,
                kind: kind.session_kind(),
            },
        )
    }

    fn from_snapshot(
        kind: TerminalKind,
        id: &str,
        title: &str,
        index: u32,
        panes: &std::collections::HashMap<String, crate::tmux::PaneMetadata>,
    ) -> Result<Self> {
        let name = Self::with_name_shape(kind, id, title, index, |derived, shape| {
            crate::tmux::pane_metadata_for_shape(panes, derived, shape)
                .map(|metadata| metadata.map_or(derived, |(name, _)| name).to_owned())
        })?;
        Ok(Self { name, kind })
    }

    fn new(kind: TerminalKind, id: &str, title: &str, index: u32) -> Self {
        Self {
            name: Self::resolve_name(kind, id, title, index),
            kind,
        }
    }

    fn exists(&self) -> bool {
        crate::tmux::session_exists(&self.name)
    }

    fn exists_live(&self) -> bool {
        crate::tmux::session_exists_live(&self.name)
    }

    fn is_pane_dead(&self) -> bool {
        is_pane_dead(&self.name)
    }

    fn create_with_size(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
    ) -> Result<()> {
        if self.exists_live() {
            return Ok(());
        }
        let config = crate::tmux::tmux_option_config(profile);

        // Host terminals pin the pane's HOME/SHELL/PATH and launch the user's
        // login shell explicitly, so they never inherit a stale value from the
        // shared tmux server's frozen base environment: a dev build started
        // with a sandboxed HOME/SHELL can win the race to start the shared
        // server and poison `default-shell` + base env for every session,
        // including release ones (#2608). Container terminals are excluded;
        // their HOME/shell belong to the container, not the host.
        // `user_shell` yields a bare `bash` when `$SHELL` is unset (a daemon
        // launched from launchd/systemd), and tmux's `default-shell` rejects
        // anything that is not an absolute path to an existing executable
        // ("not a suitable shell: bash"). Resolve it once: `default_shell` is
        // `Some` only when `which` finds an executable, and pins `default-shell`
        // only then so tmux never fails `new-session` on an unusable shell. The
        // pane's SHELL env and login command prefer that resolved path but fall
        // back to the raw name so a pane still launches when it cannot resolve.
        let host_shell = matches!(self.kind, TerminalKind::Host).then(user_shell);
        let default_shell = host_shell.as_deref().and_then(absolute_shell);
        let shell_for_pane = default_shell.as_deref().or(host_shell.as_deref());
        let home = std::env::var("HOME").unwrap_or_default();
        let path = std::env::var("PATH").unwrap_or_default();
        let (pinned_pairs, effective_cmd) = host_pane_inputs(shell_for_pane, command, &home, &path);
        // Host terminals also forward the inherited host env (DISPLAY, XDG_*,
        // DBUS, ... plus every other var under `session.inherit_host_environment`)
        // so a browser opened from the pane reaches the user's desktop;
        // container terminals keep the container's own env (#3075, #3262).
        //
        // The pinned pairs must stay last: a later export wins, and under
        // passthrough the inherited layer carries HOME/PATH too, which would
        // otherwise reintroduce #2608.
        let mut env_pairs = if matches!(self.kind, TerminalKind::Host) {
            crate::session::environment::inherited_host_env(profile)
        } else {
            Vec::new()
        };
        env_pairs.extend(pinned_pairs);

        let (mut env_file, pane_command) = if env_pairs.is_empty() {
            (None, effective_cmd)
        } else {
            let file = EphemeralEnvFile::create(&launch_script_env(env_pairs), &[])?;
            let wrapped = file.wrap_command(effective_cmd.as_deref(), None)?;
            (Some(file), Some(wrapped))
        };

        let mut args = super::session::build_create_args(
            &self.name,
            working_dir,
            &[],
            pane_command.as_deref(),
            size,
        );
        let target = format!("={}:", self.name);
        append_session_setup_args(&mut args, &target, &config, default_shell.as_deref());
        crate::tmux::append_session_kind_args(&mut args, &self.name, self.kind.session_kind());

        let output = crate::tmux::tmux_command().args(&args).output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // "duplicate session" means a concurrent caller won the race;
            // the session exists now, which is what we wanted.
            if stderr.contains("duplicate session") {
                refresh_session_cache();
                return Ok(());
            }
            bail!("Failed to create {}: {}", self.kind.label(), stderr);
        }

        if let Some(file) = env_file.as_mut() {
            // The pane unlinking the file acknowledges it; tmux `-d` can return first.
            if !file.wait_until_consumed(std::time::Duration::from_secs(5)) {
                refresh_session_cache();
                let _ = self.kill();
                bail!(
                    "{} did not consume its protected launch script",
                    self.kind.label()
                );
            }
            file.disarm();
        }
        refresh_session_cache();

        Ok(())
    }

    fn kill(&self) -> Result<()> {
        if let Some(pane_pid) = self.get_pane_pid() {
            process::kill_process_tree(pane_pid);
        }

        super::utils::kill_session_if_present(&self.name)?;

        refresh_session_cache();

        Ok(())
    }

    fn get_pane_pid(&self) -> Option<u32> {
        process::get_pane_pid(&self.name)
    }

    fn attach(&self) -> Result<()> {
        super::Session::from_name(&self.name).attach()
    }
}

pub struct TerminalSession {
    inner: PairedTerminal,
}

impl TerminalSession {
    pub fn new(id: &str, title: &str) -> Result<Self> {
        Self::new_indexed(id, title, 0)
    }

    pub fn new_indexed(id: &str, title: &str, index: u32) -> Result<Self> {
        Ok(Self {
            inner: PairedTerminal::new(TerminalKind::Host, id, title, index),
        })
    }

    /// The name of the paired terminal to ACT on: the title-derived name
    /// normally, or the live terminal carrying this session id's tail when the
    /// stored title has moved out from under it. Callers wanting the session's
    /// CURRENT name want this; [`Self::generate_name`] stays a pure derivation
    /// for computing the name to rename TO.
    pub fn resolve_name(id: &str, title: &str) -> String {
        Self::resolve_name_indexed(id, title, 0)
    }

    /// [`Self::resolve_name`] for the web dashboard's additional terminal tabs.
    pub fn resolve_name_indexed(id: &str, title: &str, index: u32) -> String {
        PairedTerminal::resolve_name(TerminalKind::Host, id, title, index)
    }

    pub(crate) fn metadata_in<'a>(
        id: &str,
        title: &str,
        index: u32,
        panes: &'a std::collections::HashMap<String, crate::tmux::PaneMetadata>,
    ) -> Result<Option<(std::borrow::Cow<'a, str>, &'a crate::tmux::PaneMetadata)>> {
        PairedTerminal::with_name_shape(TerminalKind::Host, id, title, index, |derived, shape| {
            Ok(crate::tmux::pane_metadata_for_shape(panes, derived, shape)?
                .map(|(name, metadata)| (std::borrow::Cow::Borrowed(name), metadata)))
        })
    }

    pub(crate) fn from_snapshot(
        id: &str,
        title: &str,
        index: u32,
        panes: &std::collections::HashMap<String, crate::tmux::PaneMetadata>,
    ) -> Result<Self> {
        Ok(Self {
            inner: PairedTerminal::from_snapshot(TerminalKind::Host, id, title, index, panes)?,
        })
    }

    /// [`Self::resolve_name`] for render paths: snapshot-only, never
    /// refreshing.
    pub fn resolve_name_for_display(id: &str, title: &str) -> String {
        PairedTerminal::resolve_name_for_display(TerminalKind::Host, id, title, 0)
    }

    pub fn generate_name(id: &str, title: &str) -> String {
        Self::generate_name_indexed(id, title, 0)
    }

    pub fn generate_name_indexed(id: &str, title: &str, index: u32) -> String {
        PairedTerminal::generate_name(TerminalKind::Host, id, title, index)
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn exists(&self) -> bool {
        self.inner.exists()
    }

    pub(crate) fn exists_live(&self) -> bool {
        self.inner.exists_live()
    }

    pub fn is_pane_dead(&self) -> bool {
        self.inner.is_pane_dead()
    }

    pub fn create_with_size(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
    ) -> Result<()> {
        self.inner
            .create_with_size(working_dir, command, size, profile)
    }

    pub fn kill(&self) -> Result<()> {
        self.inner.kill()
    }

    pub fn get_pane_pid(&self) -> Option<u32> {
        self.inner.get_pane_pid()
    }

    pub fn attach(&self) -> Result<()> {
        self.inner.attach()
    }
}

/// Container terminal session for sandboxed sessions.
/// Uses a separate prefix (aoe_cterm_) to allow both container and host terminals to coexist.
pub struct ContainerTerminalSession {
    inner: PairedTerminal,
}

impl ContainerTerminalSession {
    pub fn new(id: &str, title: &str) -> Result<Self> {
        Self::new_indexed(id, title, 0)
    }

    pub fn new_indexed(id: &str, title: &str, index: u32) -> Result<Self> {
        Ok(Self {
            inner: PairedTerminal::new(TerminalKind::Container, id, title, index),
        })
    }

    /// The name of the paired terminal to ACT on: the title-derived name
    /// normally, or the live terminal carrying this session id's tail when the
    /// stored title has moved out from under it. Callers wanting the session's
    /// CURRENT name want this; [`Self::generate_name`] stays a pure derivation
    /// for computing the name to rename TO.
    pub fn resolve_name(id: &str, title: &str) -> String {
        Self::resolve_name_indexed(id, title, 0)
    }

    /// [`Self::resolve_name`] for the web dashboard's additional terminal tabs.
    pub fn resolve_name_indexed(id: &str, title: &str, index: u32) -> String {
        PairedTerminal::resolve_name(TerminalKind::Container, id, title, index)
    }

    pub(crate) fn metadata_in<'a>(
        id: &str,
        title: &str,
        index: u32,
        panes: &'a std::collections::HashMap<String, crate::tmux::PaneMetadata>,
    ) -> Result<Option<(std::borrow::Cow<'a, str>, &'a crate::tmux::PaneMetadata)>> {
        PairedTerminal::with_name_shape(
            TerminalKind::Container,
            id,
            title,
            index,
            |derived, shape| {
                Ok(crate::tmux::pane_metadata_for_shape(panes, derived, shape)?
                    .map(|(name, metadata)| (std::borrow::Cow::Borrowed(name), metadata)))
            },
        )
    }

    pub(crate) fn from_snapshot(
        id: &str,
        title: &str,
        index: u32,
        panes: &std::collections::HashMap<String, crate::tmux::PaneMetadata>,
    ) -> Result<Self> {
        Ok(Self {
            inner: PairedTerminal::from_snapshot(TerminalKind::Container, id, title, index, panes)?,
        })
    }

    /// [`Self::resolve_name`] for render paths: snapshot-only, never
    /// refreshing.
    pub fn resolve_name_for_display(id: &str, title: &str) -> String {
        PairedTerminal::resolve_name_for_display(TerminalKind::Container, id, title, 0)
    }

    pub fn generate_name(id: &str, title: &str) -> String {
        Self::generate_name_indexed(id, title, 0)
    }

    pub fn generate_name_indexed(id: &str, title: &str, index: u32) -> String {
        PairedTerminal::generate_name(TerminalKind::Container, id, title, index)
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn exists(&self) -> bool {
        self.inner.exists()
    }

    pub(crate) fn exists_live(&self) -> bool {
        self.inner.exists_live()
    }

    pub fn is_pane_dead(&self) -> bool {
        self.inner.is_pane_dead()
    }

    pub fn create_with_size(
        &self,
        working_dir: &str,
        command: Option<&str>,
        size: Option<(u16, u16)>,
        profile: &str,
    ) -> Result<()> {
        self.inner
            .create_with_size(working_dir, command, size, profile)
    }

    pub fn kill(&self) -> Result<()> {
        self.inner.kill()
    }

    pub fn get_pane_pid(&self) -> Option<u32> {
        self.inner.get_pane_pid()
    }

    pub fn attach(&self) -> Result<()> {
        self.inner.attach()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux::test_helpers::TmuxTestSession;
    use crate::tmux::{Session, SESSION_PREFIX};

    fn tmux_available() -> bool {
        crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn aoe_test_running_server() -> TmuxTestSession {
        let server = TmuxTestSession::new("aoe_test_env_server");
        let status = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", server.name(), "sleep 60"])
            .status()
            .expect("start tmux server");
        assert!(status.success());
        server
    }

    /// A non-empty read, so a pane's redirect that has created but not yet
    /// filled the file is not mistaken for its contents.
    fn read_when_written(path: &std::path::Path) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let contents = std::fs::read_to_string(path).ok().filter(|c| !c.is_empty());
            if contents.is_some() || std::time::Instant::now() >= deadline {
                return contents;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn terminal_names_carry_their_kind_prefix_and_index_suffix() {
        let (id, title) = ("abc123def456", "My Project");
        let host = format!("{TERMINAL_PREFIX}My_Project_abc123de");
        let container = format!("{CONTAINER_TERMINAL_PREFIX}My_Project_abc123de");
        // Index zero keeps the legacy unsuffixed name.
        for (name, expected) in [
            (TerminalSession::generate_name(id, title), host.clone()),
            (
                TerminalSession::generate_name_indexed(id, title, 0),
                host.clone(),
            ),
            (
                TerminalSession::generate_name_indexed(id, title, 1),
                format!("{host}_t1"),
            ),
            (
                TerminalSession::generate_name_indexed(id, title, 2),
                format!("{host}_t2"),
            ),
            (
                ContainerTerminalSession::generate_name(id, title),
                container.clone(),
            ),
            (
                ContainerTerminalSession::generate_name_indexed(id, title, 0),
                container,
            ),
        ] {
            assert_eq!(name, expected);
        }
        let agent = Session::generate_name(id, title);
        assert!(agent.starts_with(SESSION_PREFIX) && agent != host);
    }

    #[test]
    fn test_container_terminal_session_generate_name() {
        let name = ContainerTerminalSession::generate_name("abc123def456", "My Project");
        assert!(name.starts_with(CONTAINER_TERMINAL_PREFIX));
        assert!(name.contains("My_Project"));
        assert!(name.contains("abc123de"));
    }

    /// A session id long enough that `truncate_id(.., 8)` truncates, so the
    /// tests exercise the real `_<id8>` tail.
    const ID: &str = "abc12345deadbeef";

    #[test]
    fn name_suffix_keeps_terminal_indices_from_resolving_onto_each_other() {
        // The tail is what resolution matches on, so index isolation lives here.
        // `_t10` must not satisfy index 1's tail, which holds only because the
        // match is anchored at the very end of the name.
        let zero = PairedTerminal::name_suffix(ID, 0);
        let one = PairedTerminal::name_suffix(ID, 1);
        let ten = PairedTerminal::name_suffix(ID, 10);
        assert_eq!(zero, "_abc12345");
        assert_eq!(one, "_abc12345_t1");
        assert_eq!(ten, "_abc12345_t10");
        let named =
            |idx: u32| PairedTerminal::generate_name(TerminalKind::Host, ID, "Vikings", idx);
        assert!(!named(1).ends_with(&zero), "index 1 must not match index 0");
        assert!(!named(0).ends_with(&one), "index 0 must not match index 1");
        assert!(
            !named(10).ends_with(&one),
            "index 10 must not match index 1"
        );
        assert!(named(10).ends_with(&ten));
    }

    #[test]
    #[serial_test::serial]
    fn resolve_name_adopts_a_retitled_terminal_and_ignores_other_indices() {
        // #3157 for the paired terminal: the title moved, the terminal kept the
        // name it was created under. Reopening the terminal view must reattach
        // to the running shell instead of spawning a fresh one beside it.
        let guard = crate::tmux::SessionCacheGuard::capture();
        let stale = TerminalSession::generate_name(ID, "Vikings");
        let stale_t1 = TerminalSession::generate_name_indexed(ID, "Vikings", 1);
        guard.force_present(&[stale.as_str(), stale_t1.as_str()]);

        assert_eq!(TerminalSession::resolve_name(ID, "Refactor billing"), stale);
        // Through the constructor too: that is the path every call site takes,
        // so `create` adopts the running shell instead of spawning beside it.
        assert_eq!(
            TerminalSession::new(ID, "Refactor billing")
                .expect("terminal")
                .name(),
            stale
        );
        assert_eq!(
            TerminalSession::resolve_name_indexed(ID, "Refactor billing", 1),
            stale_t1,
            "each terminal tab resolves onto its own index, not another's"
        );
        // Index 2 was never created, so it keeps the name it will be spawned
        // under rather than adopting tab 0 or 1.
        assert_eq!(
            TerminalSession::resolve_name_indexed(ID, "Refactor billing", 2),
            TerminalSession::generate_name_indexed(ID, "Refactor billing", 2)
        );
    }

    #[test]
    #[serial_test::serial]
    fn resolve_name_keeps_host_and_container_terminals_apart() {
        // Only the container terminal is live. The host terminal must NOT adopt
        // it: they are different panes with different shells.
        let guard = crate::tmux::SessionCacheGuard::capture();
        let container = ContainerTerminalSession::generate_name(ID, "Vikings");
        guard.force_present(&[container.as_str()]);

        assert_eq!(
            ContainerTerminalSession::resolve_name(ID, "Refactor billing"),
            container
        );
        assert_eq!(
            ContainerTerminalSession::new(ID, "Refactor billing")
                .expect("container terminal")
                .name(),
            container
        );
        assert_eq!(
            TerminalSession::resolve_name(ID, "Refactor billing"),
            TerminalSession::generate_name(ID, "Refactor billing"),
            "a live container terminal is not the host terminal"
        );
    }

    #[test]
    #[serial_test::serial]
    fn physical_creators_ignore_stale_positive_session_cache() {
        crate::tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", "/bin/sh")]);
        let cache = crate::tmux::SessionCacheGuard::capture();
        for kind in [
            None,
            Some(TerminalKind::Host),
            Some(TerminalKind::Container),
        ] {
            let guard = TmuxTestSession::new("aoe_stale_positive_claim");
            cache.force_present(&[guard.name()]);
            match kind {
                None => Session::from_name(guard.name()).create_with_size(
                    "/tmp",
                    Some("exec cat"),
                    Some((80, 24)),
                    "default",
                ),
                Some(kind) => PairedTerminal {
                    name: guard.name().to_string(),
                    kind,
                }
                .create_with_size(
                    "/tmp",
                    Some("exec cat"),
                    Some((80, 24)),
                    "default",
                ),
            }
            .expect("a stale cached positive must not suppress physical creation");
            let pane = crate::tmux::test_helpers::only_pane_id(guard.name());
            crate::tmux::test_helpers::wait_for_pane_command(&pane, "cat");
        }
    }

    #[test]
    fn host_pane_inputs_inject_env_and_a_login_shell_only_on_the_host() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        // (shell, command, home, path) -> (env, command)
        let cases = [
            (
                (Some("/bin/zsh"), None, "/Users/me", "/usr/bin:/bin"),
                (
                    env(&[
                        ("HOME", "/Users/me"),
                        ("PATH", "/usr/bin:/bin"),
                        ("SHELL", "/bin/zsh"),
                    ]),
                    Some("'/bin/zsh' -l"),
                ),
            ),
            (
                (Some("/bin/zsh"), Some("htop"), "/Users/me", "/bin"),
                (
                    env(&[
                        ("HOME", "/Users/me"),
                        ("PATH", "/bin"),
                        ("SHELL", "/bin/zsh"),
                    ]),
                    Some("htop"),
                ),
            ),
            (
                (Some("/bin/bash"), None, "", ""),
                (env(&[("SHELL", "/bin/bash")]), Some("'/bin/bash' -l")),
            ),
            // A container pane (no host shell) is passed through untouched.
            (
                (None, Some("bash -lc enter"), "/Users/me", "/bin"),
                (vec![], Some("bash -lc enter")),
            ),
            ((None, None, "/Users/me", "/bin"), (vec![], None)),
        ];
        for ((shell, command, home, path), (want_env, want_command)) in cases {
            let (got_env, got_command) = host_pane_inputs(shell, command, home, path);
            assert_eq!(got_env, want_env, "{shell:?} {command:?}");
            assert_eq!(
                got_command.as_deref(),
                want_command,
                "{shell:?} {command:?}"
            );
        }
    }

    #[test]
    fn absolute_shell_resolves_bare_name_and_rejects_missing() {
        // Hermetic: resolve against a controlled directory rather than the
        // process `$PATH`, so the result does not depend on which shells the
        // host happens to have installed. tmux's `default-shell` needs an
        // absolute path; an unknown name yields None so create_with_size skips
        // the option instead of failing `new-session`.
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("aoe-test-shell");
        std::fs::write(&bin, b"#!/bin/sh\n").expect("write shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let paths = Some(dir.path().as_os_str());
        // `which_in` returns the search dir joined with the name verbatim, so
        // the resolved path equals the planted shim exactly.
        let resolved = absolute_shell_in("aoe-test-shell", paths).expect("shim must resolve");
        assert_eq!(std::path::Path::new(&resolved), bin);
        assert_eq!(absolute_shell_in("aoe-not-a-real-shell-xyzzy", paths), None);
    }

    /// #5499: inherited values reach the pane through the launch script, and
    /// tmux's argv carries only that script's path.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn test_inherited_env_stays_out_of_tmux_argv() {
        use crate::session::environment::shell_escape;
        use std::os::unix::fs::PermissionsExt;

        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // Already running without the sentinels, so only the script can deliver them.
        let server = aoe_test_running_server();
        let status = crate::tmux::tmux_command()
            .args(["set-environment", "-g", "-u", "COLORTERM"])
            .status()
            .expect("clear the server's COLORTERM");
        assert!(status.success(), "{}", server.name());
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());

        let bin = tmp.path().join("shim-bin");
        std::fs::create_dir(&bin).unwrap();
        let argv_log = tmp.path().join("argv.log");
        let shim = bin.join("tmux");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> {}\nexec {} \"$@\"\n",
                shell_escape(&argv_log.to_string_lossy()),
                shell_escape(&which::which("tmux").unwrap().to_string_lossy()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let key = "PASSTHROUGH_TEST_5499";
        let secret = "argv-leak-sentinel-5499";
        let colorterm = "host-truecolor-5499";
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = crate::session::test_support::EnvGuard::set(&[
            (key, secret),
            ("COLORTERM", colorterm),
            ("PATH", path.as_str()),
            ("SHELL", "/bin/sh"),
        ]);
        let config_path = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "[session]\ninherit_host_environment = true\n").unwrap();

        type Create = fn(&str, &str) -> Result<()>;
        let cases: [(&str, Create); 2] = [
            ("aoe_test_argv_agent", |name, command| {
                Session::from_name(name).create_with_size(
                    "/tmp",
                    Some(command),
                    Some((80, 24)),
                    "default",
                )
            }),
            ("aoe_test_argv_host", |name, command| {
                PairedTerminal {
                    name: name.to_string(),
                    kind: TerminalKind::Host,
                }
                .create_with_size("/tmp", Some(command), Some((80, 24)), "default")
            }),
        ];
        for (name, create) in cases {
            let guard = TmuxTestSession::new(name);
            let output = tmp.path().join(name);
            std::fs::write(&argv_log, "").unwrap();
            let command = format!(
                "printf '%s\\n%s' \"${key}\" \"$COLORTERM\" > {output}; exec sleep 30",
                output = shell_escape(&output.to_string_lossy()),
            );
            create(guard.name(), &command).expect("create session");

            assert_eq!(
                read_when_written(&output),
                Some(format!("{secret}\n{colorterm}")),
                "{name}: the pane must receive the inherited values"
            );

            let argv = std::fs::read_to_string(&argv_log).unwrap();
            assert!(argv.contains("new-session"), "{name}: {argv}");
            assert!(!argv.contains(secret), "{name} leaked into argv: {argv}");
            let script = argv
                .lines()
                .find(|line| line.starts_with("exec "))
                .and_then(|line| line.rsplit('\'').nth(1))
                .unwrap_or_else(|| panic!("{name}: no launch script in argv: {argv}"));
            assert!(
                !std::path::Path::new(script).exists(),
                "{name}: the launch script must be removed after use"
            );
        }
    }

    /// A csh-family login shell cannot run the POSIX launch script, so another
    /// shell runs it and then starts the user's. The shim stands in for tcsh:
    /// tmux runs pane commands through it with `-c` as its `default-shell`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn test_csh_family_host_terminal_launches_login_shell_after_posix_script() {
        use crate::session::environment::shell_escape;
        use std::os::unix::fs::PermissionsExt;

        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        for shell_name in ["csh", "tcsh"] {
            let tmp = tempfile::tempdir().unwrap();
            let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
            let output = tmp.path().join("login");
            let shell = tmp.path().join(shell_name);
            std::fs::write(
                &shell,
                format!(
                    "#!/bin/sh\ncase \"$1\" in -c) exec /bin/sh -c \"$2\";; esac\n\
                     printf '%s\\n%s' \"$*\" \"$CSH_TEST_5499\" > {}\nexec sleep 30\n",
                    shell_escape(&output.to_string_lossy()),
                ),
            )
            .unwrap();
            std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("CSH_TEST_5499", "from-launch-script"),
                ("SHELL", shell.to_str().unwrap()),
            ]);
            let config_path = crate::session::config::config_path().unwrap();
            std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
            std::fs::write(&config_path, "[session]\ninherit_host_environment = true\n").unwrap();

            let guard = TmuxTestSession::new(&format!("aoe_test_login_{shell_name}"));
            PairedTerminal {
                name: guard.name().to_string(),
                kind: TerminalKind::Host,
            }
            .create_with_size("/tmp", None, Some((80, 24)), "default")
            .expect("create host terminal");

            assert_eq!(
                read_when_written(&output).as_deref(),
                Some("-l\nfrom-launch-script"),
                "{shell_name} must start as the login shell with the exported value"
            );
        }
    }

    /// Container terminals keep the container's own env; the host desktop env
    /// (DISPLAY, XDG_*, SSH_AUTH_SOCK, ...) must NOT leak into them. Drive the
    /// real `create_with_size` for a container terminal (a plain command, no
    /// Docker) and assert the sentinel is absent, locking the `matches!(Host)`
    /// exclusion so dropping the guard is caught (#3075).
    #[test]
    #[serial_test::serial]
    fn test_container_terminal_excludes_desktop_env() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }

        // Already running without the sentinel, so its base env cannot supply it.
        let _server = aoe_test_running_server();
        let key = "XDG_AOE_TERM_ENV_TEST_3075_CTR";
        let _env = crate::session::test_support::EnvGuard::set(&[(key, "must-not-leak")]);

        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("seen");
        let guard = TmuxTestSession::new("aoe_test_term_ctr_excl");
        let session = PairedTerminal {
            name: guard.name().to_string(),
            kind: TerminalKind::Container,
        };
        session
            .create_with_size(
                "/tmp",
                Some(&format!(
                    "printf '%s' \"${{{key}-absent}}\" > {}; exec sleep 30",
                    crate::session::environment::shell_escape(&output.to_string_lossy())
                )),
                Some((80, 24)),
                "default",
            )
            .expect("create container terminal");

        assert_eq!(
            read_when_written(&output).as_deref(),
            Some("absent"),
            "a container terminal must NOT inherit the host desktop/session env (#3075)"
        );
    }
}
