//! The tmux pane behind a plugin page's terminal view: one per page, started on request and
//! kept until the plugin no longer provides it.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Context, Result};
use aoe_plugin_api::UiSlot;

use super::launch::{LaunchResolver, OsLaunchResolver};
use super::registry::PluginRegistry;
use super::ui_state::{TerminalPage, TerminalPageState};
use crate::session::environment::shell_escape;
use crate::session::Config;
use crate::tmux::utils::{append_session_setup_args, probe_pane, sanitize_session_name, PaneProbe};
use crate::tmux::{
    append_session_kind_args, run_tmux_command_with_timeout, tmux_no_server_running, SessionKind,
    PAGE_PREFIX,
};

/// Keeps a start from landing between a cleanup's read of the plugins and its kills. Holds whether
/// a view may be running, at first from an earlier Daemon, so that cleanup asks tmux only then.
static PANES: Mutex<bool> = Mutex::new(true);

fn lock() -> MutexGuard<'static, bool> {
    PANES.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("No installed plugin declares this terminal view")]
    Unknown,
    #[error("The plugin is off or needs approval")]
    Inactive,
    #[error(transparent)]
    NotRunning(crate::session::PaneNotRunning),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

/// Plugins as they are on disk now: another process may have turned one off, changed or removed
/// it, and the grant has to match the manifest whose command runs.
fn plugins_on_disk() -> Result<(Config, PluginRegistry)> {
    let config = Config::load()?;
    #[cfg(any(test, debug_assertions))]
    super::fetch::test_gate::reach(&super::plugins_dir()?, "terminal-config-read");
    let registry = PluginRegistry::load(&config);
    Ok((config, registry))
}

fn digest(parts: &[&str], len: usize) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(parts.join("\0"));
    let mut hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    hex.truncate(len);
    hex
}

/// The start of every page pane's name here. It names the app dir, because Daemons of two app dirs
/// can share one tmux server and must not stop each other's panes.
fn name_prefix() -> Result<String> {
    let app_dir = crate::session::get_app_dir()?;
    Ok(format!(
        "{PAGE_PREFIX}{}_",
        digest(&[&app_dir.to_string_lossy()], 8)
    ))
}

/// Has a digest, since sanitizing can give two plugins the same readable part.
fn plugin_prefix(prefix: &str, plugin_id: &str) -> String {
    format!(
        "{prefix}{}_{}",
        sanitize_session_name(plugin_id),
        digest(&[plugin_id], 8)
    )
}

fn session_name(prefix: &str, plugin_id: &str, page_id: &str) -> String {
    format!(
        "{}_{}",
        plugin_prefix(prefix, plugin_id),
        digest(&[page_id], 12)
    )
}

/// The page's tmux session, whether this call started it, and its input pane, read before another
/// open can replace it. A view that ended starts again, and with `restart` so does a running one;
/// with `only_if_running` nothing starts.
pub fn open(
    plugin_id: &str,
    page_id: &str,
    size: Option<(u16, u16)>,
    restart: bool,
    only_if_running: bool,
) -> Result<Opened, OpenError> {
    let mut may_run = lock();
    let (config, registry) = plugins_on_disk()?;
    let plugin = registry.get(plugin_id).ok_or(OpenError::Unknown)?;
    let command = plugin
        .manifest
        .page_terminal(page_id)
        .ok_or(OpenError::Unknown)?;
    if !plugin.active() {
        return Err(OpenError::Inactive);
    }
    super::install::check_recovery_evidence()
        .context("plugin terminal view fenced pending manual recovery")?;
    let name = session_name(&name_prefix()?, plugin_id, page_id);
    let pane = probe_pane(&name);
    match pane {
        PaneProbe::Alive if !restart => {
            let input_pane = input_pane(&name);
            if only_if_running && input_pane.is_none() {
                return Err(if crate::tmux::utils::pane_ended(&name) {
                    OpenError::NotRunning(crate::session::PaneNotRunning)
                } else {
                    anyhow::anyhow!("tmux did not answer").into()
                });
            }
            return Ok((name, false, input_pane));
        }
        PaneProbe::Unknown => return Err(anyhow::anyhow!("tmux did not answer").into()),
        _ if only_if_running => return Err(OpenError::NotRunning(crate::session::PaneNotRunning)),
        _ => {}
    }
    // Accepted: tmux runs the path, so an update landing after this check gets its new, approved
    // program started with the old arguments.
    let program = super::contributions::resolve_under_dir(plugin, &command[0])
        .filter(|path| OsLaunchResolver::default().is_executable(path))
        .with_context(|| {
            format!(
                "{} is missing, not executable or outside the plugin",
                command[0]
            )
        })?;
    let program = program
        .to_str()
        .context("the plugin's path is not UTF-8")?
        .to_owned();
    let words: Vec<String> = std::iter::once(&program)
        .chain(&command[1..])
        .map(|word| shell_escape(word))
        .collect();
    // Accepted: a tmux error in `start` after this still leaves the page with no view.
    if pane != PaneProbe::Missing {
        stop(&name)?;
    }
    *may_run = true;
    start(&name, &format!("exec {}", words.join(" ")), size, &config)?;
    tracing::info!(target: "plugin.host", plugin = plugin_id, page = page_id, "started plugin terminal view");
    let input_pane = input_pane(&name);
    Ok((name, true, input_pane))
}

fn start(name: &str, command: &str, size: Option<(u16, u16)>, config: &Config) -> Result<()> {
    // Not the plugin's folder, which an update replaces under a running view.
    let cwd = dirs::home_dir().unwrap_or_else(|| "/".into());
    let mut args: Vec<String> = ["new-session", "-d", "-s", name, "-c"]
        .map(str::to_owned)
        .into();
    args.push(cwd.to_string_lossy().into_owned());
    if let Some((cols, rows)) = size {
        args.extend(["-x".into(), cols.to_string(), "-y".into(), rows.to_string()]);
    }
    args.push(command.to_owned());
    let target = format!("={name}:");
    append_session_setup_args(&mut args, &target, config, None);
    append_session_kind_args(&mut args, &target, SessionKind::Page);
    let output = run_tmux_command_with_timeout(crate::tmux::tmux_command().args(&args))?;
    if !output.status.success() {
        bail!(
            "tmux could not start the terminal view: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    crate::tmux::refresh_session_cache();
    Ok(())
}

fn stop(name: &str) -> Result<()> {
    if let Some(pid) = crate::process::get_pane_pid(name) {
        crate::process::kill_process_tree(pid);
    }
    crate::tmux::utils::kill_session_if_present(name)
}

/// The tmux session, whether it was started, and the pane to type into.
pub type Opened = (String, bool, Option<crate::session::LegacyToolObservation>);

/// The identity of the view's pane, while its program runs.
pub fn input_pane(name: &str) -> Option<crate::session::LegacyToolObservation> {
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    let (pane, state, _) = crate::tmux::utils::observe_pane(name, &deadline).ok()??;
    (state == PaneProbe::Alive).then_some(pane)
}

/// The running views, each with whether its program ended. `None` when that can't be told: without
/// tmux, or without a folder for its output.
fn views(prefix: &str) -> Result<Option<HashMap<String, bool>>> {
    let output = match run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
        "list-panes",
        "-a",
        "-F",
        "#{@aoe_kind}|#{pane_dead}|#{session_name}",
    ])) {
        Ok(output) if output.status.success() => output,
        Ok(output) if tmux_no_server_running(&output.stderr) => return Ok(Some(HashMap::new())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(output) => bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
        Err(error) => return Err(error.into()),
    };
    // An agent's title can give it a name with this prefix. The program has the first pane, as in
    // `probe_pane`; reversed, so that it is the one kept.
    let views = String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .filter_map(|line| line.split_once('|'))
        .filter(|(kind, _)| SessionKind::from_marker(kind) == Some(SessionKind::Page))
        .filter_map(|(_, view)| view.split_once('|'))
        .filter(|(_, name)| name.starts_with(prefix))
        .map(|(dead, name)| (name.to_owned(), dead == "1"))
        .collect();
    Ok(Some(views))
}

/// Name the tmux session of each page whose program runs, and mark those whose program ended.
/// Clients poll this, so it asks tmux only when a view may run.
pub fn mark_views(pages: &mut [TerminalPage]) {
    if !*lock() {
        return;
    }
    let Ok(prefix) = name_prefix() else { return };
    let Ok(Some(views)) = views(&prefix) else {
        return;
    };
    for page in pages {
        let name = session_name(&prefix, &page.plugin_id, &page.id);
        match views.get(&name) {
            Some(false) => page.tmux_session = Some(name),
            Some(true) if page.state == TerminalPageState::Ready => {
                page.state = TerminalPageState::Stopped;
            }
            _ => {}
        }
    }
}

/// Stop the views of pages no active plugin declares: removed, turned off, or approval withdrawn.
/// An update keeps its running view, which may hold text not sent yet.
pub(crate) fn stop_undeclared() {
    let mut may_run = lock();
    if !*may_run {
        return;
    }
    match try_stop_undeclared() {
        Ok(found) => *may_run = found,
        Err(error) => {
            tracing::warn!(target: "plugin.host", "could not clean up plugin terminal views: {error:#}")
        }
    }
}

/// Whether a view may be running. They are listed before the plugins are read, so one whose plugin
/// was turned on in between isn't taken for undeclared.
fn try_stop_undeclared() -> Result<bool> {
    let prefix = name_prefix()?;
    let Some(running) = views(&prefix)? else {
        return Ok(true);
    };
    let running: Vec<&str> = running.keys().map(String::as_str).collect();
    if running.is_empty() {
        return Ok(false);
    }
    // Asked twice: an update that ends while the config and the plugins are read can make an active
    // plugin look unapproved.
    for name in undeclared(&prefix, &undeclared(&prefix, &running)?)? {
        match stop(name) {
            Ok(()) => {
                tracing::info!(target: "plugin.host", session = name, "stopped plugin terminal view")
            }
            Err(error) => {
                tracing::warn!(target: "plugin.host", session = name, "could not stop plugin terminal view: {error:#}")
            }
        }
    }
    crate::tmux::refresh_session_cache();
    Ok(true)
}

/// The views among `running` whose page no active plugin declares.
fn undeclared<'a>(prefix: &str, running: &[&'a str]) -> Result<Vec<&'a str>> {
    // The plugins read during an update don't tell whether the one it replaces still has its view.
    let mut updating = super::install::plugins_being_updated()?;
    let (config, registry) = plugins_on_disk()?;
    updating.extend(super::install::plugins_being_updated()?);
    let updating: Vec<String> = updating
        .iter()
        .filter(|id| config.plugins.get(*id).is_some_and(|p| p.enabled))
        // `<id>.bak` can be an installed plugin of its own.
        .filter(|id| registry.get(&format!("{id}.bak")).is_none())
        .map(|id| plugin_prefix(prefix, id))
        .collect();
    let declared: HashSet<String> = registry
        .active()
        .flat_map(|p| p.manifest.ui.iter().map(move |u| (p.id(), u)))
        .filter(|(_, u)| u.slot == UiSlot::Page && !u.terminal.is_empty())
        .map(|(id, u)| session_name(prefix, id, &u.id))
        .collect();
    Ok(running
        .iter()
        .copied()
        .filter(|name| {
            !declared.contains(*name)
                && !name
                    .rsplit_once('_')
                    .is_some_and(|(plugin, _)| updating.iter().any(|id| id == plugin))
        })
        .collect())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::test_support::EnvGuard;
    use crate::session::{update_config, CapabilityGrant, PluginConfig};
    use crate::tmux::fork_probe;
    use crate::tmux::test_helpers::{require_tmux, TmuxTestSession};
    use std::os::unix::fs::{symlink, PermissionsExt};

    const ID: &str = "acme.board";

    fn install(terminal: &[&str], enabled: bool, approved: bool) {
        install_as(ID, terminal, enabled, approved);
    }

    /// Writes the plugin with `terminal` for its page; only `approved` grants this manifest.
    fn install_as(id: &str, terminal: &[&str], enabled: bool, approved: bool) {
        let manifest = format!(
            "id = \"{id}\"\nname = \"Board\"\nversion = \"1.0.0\"\napi_version = {}\n\
             capabilities = [\"process.spawn\"]\n\n[[ui]]\nslot = \"page\"\nid = \"board\"\n\
             title = \"Board\"\nentry = \"board.html\"\nterminal = {terminal:?}\n",
            aoe_plugin_api::API_VERSION
        );
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
        let hash = aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes());
        let grant = CapabilityGrant {
            manifest_hash: if approved {
                hash
            } else {
                "sha256:older".into()
            },
            capabilities: vec!["process.spawn".into()],
            env_policy: None,
            run_files: crate::plugin::run_files::read(
                &dir,
                &aoe_plugin_api::PluginManifest::from_toml_str(&manifest).unwrap(),
            )
            .unwrap(),
            takeover_policy: None,
            adapter_digests: Default::default(),
            granted_at: crate::time::Timestamp::now(),
        };
        let entry = PluginConfig {
            enabled,
            grant: Some(grant),
            ..PluginConfig::default()
        };
        update_config(|config| config.plugins.insert(id.into(), entry)).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn an_enabled_plugins_row_says_whether_it_is_approved() {
        let _home = crate::session::test_support::isolate_app_dir();
        for (enabled, approved, state) in [
            (true, true, Some(TerminalPageState::Ready)),
            (true, false, Some(TerminalPageState::NeedsApproval)),
            (false, true, None),
        ] {
            install(&["bin/view"], enabled, approved);
            let (config, registry) = plugins_on_disk().unwrap();
            let plugin = registry.get(ID).unwrap();
            let mut states = plugin.terminal_pages(&config).map(|page| page.state);
            assert_eq!(states.next(), state, "{enabled} {approved}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_view_runs_only_for_an_approved_plugin_and_ends_with_it() {
        require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let ran = home.path().join("it's; here");
        let view = ["bin/view", ran.to_str().unwrap()];
        install(&view, true, true);
        let bin = crate::plugin::plugins_dir().unwrap().join(ID).join("bin");
        let script = home.path().join("outside");
        std::fs::write(&script, "#!/bin/sh\n: > \"$1\"\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::copy(&script, bin.join("view")).unwrap();
        symlink(&script, bin.join("link")).unwrap();

        install(&view, false, true);
        assert!(matches!(
            open(ID, "board", None, false, false),
            Err(OpenError::Inactive)
        ));
        install(&view, true, false);
        assert!(matches!(
            open(ID, "board", None, false, false),
            Err(OpenError::Inactive)
        ));
        install(&["bin/link"], true, true);
        assert!(matches!(
            open(ID, "board", None, false, false),
            Err(OpenError::Failed(_))
        ));
        install(&view, true, true);
        assert!(matches!(
            open(ID, "other", None, false, false),
            Err(OpenError::Unknown)
        ));

        // Another app dir's view on the same tmux server.
        let foreign = TmuxTestSession::from_name(format!("{PAGE_PREFIX}00000000_x"));
        start(foreign.name(), "exec sleep 600", None, &Config::default()).unwrap();
        // Both hold `PANES`, so a tmux that hangs must not hang them.
        let bounded = crate::tmux::TMUX_COMMAND_EXECUTIONS.get();
        let _ = fork_probe::take();
        let probe = fork_probe::arm();
        let (name, created, _) = open(ID, "board", Some((80, 24)), false, false).unwrap();
        let _session = TmuxTestSession::from_name(&name);
        assert!(created);
        let wait_for_program = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !ran.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the program never ran"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        wait_for_program();

        let first = input_pane(&name).unwrap();
        std::fs::remove_file(&ran).unwrap();
        let (again, created, _) = open(ID, "board", None, true, false).unwrap();
        assert_eq!((again, created), (name.clone(), true));
        let second = input_pane(&name).unwrap();
        assert_ne!(second, first);
        // A pane still launching its shell would lose its program to the rename below.
        wait_for_program();

        // A restart that cannot start the program leaves the running one alone.
        std::fs::rename(bin.join("view"), bin.join("gone")).unwrap();
        assert!(open(ID, "board", None, true, false).is_err());
        assert_eq!(input_pane(&name).unwrap(), second);
        std::fs::rename(bin.join("gone"), bin.join("view")).unwrap();

        // An approved update to another command keeps the running view.
        install(&["bin/view", "new"], true, true);
        stop_undeclared();
        let (again, created, _) = open(ID, "board", None, false, false).unwrap();
        assert_eq!((again, created), (name.clone(), false));

        let page = TerminalPage {
            plugin_id: ID.into(),
            id: "board".into(),
            title: "Board".into(),
            state: TerminalPageState::Ready,
            tmux_session: None,
        };
        let state = || {
            let mut pages = [page.clone()];
            mark_views(&mut pages);
            let [page] = pages;
            (page.state, page.tmux_session)
        };
        assert_eq!(state(), (TerminalPageState::Ready, Some(name.clone())));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        crate::process::kill_process_tree(crate::process::get_pane_pid(&name).unwrap());
        while probe_pane(&name) != PaneProbe::Dead {
            assert!(
                std::time::Instant::now() < deadline,
                "the program never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // A pane the person added does not stand in for the program.
        let shell = ["new-window", "-d", "-t", &name, "exec sleep 600"];
        let added = run_tmux_command_with_timeout(crate::tmux::tmux_command().args(shell));
        assert!(added.unwrap().status.success());
        assert_eq!(state(), (TerminalPageState::Stopped, None));

        install(&view, true, false);
        stop_undeclared();
        drop(probe);
        assert_eq!(
            fork_probe::take(),
            crate::tmux::TMUX_COMMAND_EXECUTIONS.get() - bounded
        );
        assert_eq!(probe_pane(&name), PaneProbe::Missing);
        assert_eq!(probe_pane(foreign.name()), PaneProbe::Alive);

        // Once none is left, cleanup doesn't ask tmux again.
        stop_undeclared();
        let _probe = fork_probe::arm();
        stop_undeclared();
        assert_eq!(fork_probe::take(), 0);
    }

    #[test]
    #[serial_test::serial]
    fn cleanup_stops_only_the_views_no_plugin_provides() {
        require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        let prefix = name_prefix().unwrap();
        // Alike in their first 20 characters; the first is being updated.
        let (updating, off) = ("acme.a-long-plugin-name.one", "acme.a-long-plugin-name.two");
        install_as(updating, &["v"], true, false);
        let old = crate::plugin::plugins_dir()
            .unwrap()
            .join(format!("{updating}.bak"));
        std::fs::create_dir(old).unwrap();
        install_as(off, &["v"], false, true);
        // Not being updated: the other one is a plugin of its own.
        install_as(ID, &["v"], true, false);
        install_as(&format!("{ID}.bak"), &["v"], true, true);
        let view = |id: &str| {
            let session = TmuxTestSession::from_name(session_name(&prefix, id, "board"));
            start(session.name(), "exec sleep 600", None, &Config::default()).unwrap();
            session
        };
        let (updating, off, unapproved) = (view(updating), view(off), view(ID));

        let title = prefix.strip_prefix(crate::tmux::SESSION_PREFIX).unwrap();
        let agent =
            TmuxTestSession::from_name(crate::tmux::Session::generate_name("abcd1234", title));
        assert!(agent.name().starts_with(&prefix));
        let mut args: Vec<String> = ["new-session", "-d", "-s", agent.name(), "exec sleep 600"]
            .map(str::to_owned)
            .into();
        let target = format!("={}:", agent.name());
        append_session_kind_args(&mut args, &target, SessionKind::Agent);
        let created =
            run_tmux_command_with_timeout(crate::tmux::tmux_command().args(&args)).unwrap();
        assert!(created.status.success(), "{created:?}");

        // A list that could not be read leaves the views to the next cleanup.
        *lock() = true;
        {
            let gone = home.path().join("gone");
            let _tmpdir = EnvGuard::set(&[("TMPDIR", &gone)]);
            stop_undeclared();
        }
        assert_eq!(probe_pane(off.name()), PaneProbe::Alive);

        stop_undeclared();
        for (session, expected) in [
            (&updating, PaneProbe::Alive),
            (&off, PaneProbe::Missing),
            (&unapproved, PaneProbe::Missing),
            (&agent, PaneProbe::Alive),
        ] {
            assert_eq!(probe_pane(session.name()), expected, "{}", session.name());
        }

        // An update that ends between cleanup's reads of the config and of the plugins.
        install_as(ID, &["v"], true, true);
        let updated = view(ID);
        let plugins = crate::plugin::plugins_dir().unwrap();
        let mut gate = crate::plugin::fetch::test_gate::install(&plugins, "terminal-config-read");
        let cleanup = std::thread::spawn(stop_undeclared);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while gate.entered.try_recv().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "cleanup never read the config"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        install_as(ID, &["new"], true, true);
        gate.release();
        cleanup.join().unwrap();
        assert_eq!(probe_pane(updated.name()), PaneProbe::Alive);
    }
}
