//! The tmux pane behind a plugin page's terminal view: one per page, started on request and
//! kept until the plugin no longer provides it.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Context, Result};
use aoe_plugin_api::UiSlot;

use super::launch::{LaunchResolver, OsLaunchResolver};
use super::registry::{LoadedPlugin, PluginRegistry, ValidationState};
use super::ui_state::{TerminalPage, TerminalPageState};
use crate::session::environment::shell_escape;
use crate::session::Config;
pub use crate::tmux::utils::input_pane;
use crate::tmux::utils::{
    append_session_setup_args, name_digest, probe_pane, running_by_kind, sanitize_session_name,
    sessions_by_kind, PaneProbe,
};
use crate::tmux::{
    append_session_kind_args, run_tmux_command_with_timeout, SessionKind, PAGE_PREFIX,
};

/// The version whose program a view runs, as a JSON string, or `null` for a dev install, which no
/// withdrawal applies to. On the tmux session, because the view outlives updates and Daemons.
const VERSION_OPTION: &str = "@aoe_plugin_version";

/// Keeps a start from landing between a cleanup's read of the plugins and its kills. Holds whether
/// a view may be running, at first from an earlier Daemon, so that cleanup asks tmux only then.
static PANES: Mutex<bool> = Mutex::new(true);

/// The last cleanup left a view that it could not check or stop, or whose plugin is being updated.
static CLEANUP_DUE: AtomicBool = AtomicBool::new(false);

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

/// The start of every page pane's name here. It names the app dir, because Daemons of two app dirs
/// can share one tmux server and must not stop each other's panes.
pub(crate) fn name_prefix() -> Result<String> {
    let app_dir = crate::session::get_app_dir()?;
    Ok(format!(
        "{PAGE_PREFIX}{}_",
        name_digest(&[&app_dir.to_string_lossy()], 8)
    ))
}

/// Has a digest, since sanitizing can give two plugins the same readable part.
fn plugin_prefix(prefix: &str, plugin_id: &str) -> String {
    format!(
        "{prefix}{}_{}",
        sanitize_session_name(plugin_id),
        name_digest(&[plugin_id], 8)
    )
}

fn session_name(prefix: &str, plugin_id: &str, page_id: &str) -> String {
    format!(
        "{}_{}",
        plugin_prefix(prefix, plugin_id),
        name_digest(&[page_id], 12)
    )
}

/// A view as one look at tmux found it. Stopping it goes by `server` and `id`, which never name a
/// later view of the same page.
struct View {
    name: String,
    /// The tmux server's pid: a new server gives out the same ids again.
    server: String,
    id: String,
    /// `None` when nothing was recorded, `Some(None)` for a dev install.
    version: Option<Option<String>>,
}

impl View {
    fn fields() -> String {
        format!("#{{pid}}|#{{session_id}}|#{{{VERSION_OPTION}}}")
    }

    fn parse(name: &str, fields: &str) -> Option<Self> {
        let mut fields = fields.splitn(3, '|');
        let server = fields.next()?;
        let id = fields.next()?;
        server.parse::<u32>().ok().filter(|pid| *pid > 1)?;
        let digits = id.strip_prefix('$')?;
        if digits.is_empty() || !digits.bytes().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            name: name.to_owned(),
            server: server.to_owned(),
            id: id.to_owned(),
            version: fields.next().and_then(|v| serde_json::from_str(v).ok()),
        })
    }
}

/// The page views tmux has now; `None` without tmux.
fn views(prefix: &str) -> Result<Option<Vec<View>>> {
    let sessions = sessions_by_kind(SessionKind::Page, prefix, &View::fields())?;
    Ok(sessions.map(|sessions| {
        sessions
            .iter()
            .filter_map(|(name, fields)| View::parse(name, fields))
            .collect()
    }))
}

/// The view `name` names, also one that a failed start left without its kind.
fn view_named(name: &str) -> Result<View> {
    let output = run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
        "list-panes",
        "-s",
        "-t",
        &format!("={name}:"),
        "-F",
        &View::fields(),
    ]))?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .and_then(|fields| View::parse(name, fields))
        .context("tmux did not answer")
}

/// The active plugin of a page with a terminal view, and the view's command.
pub fn find<'a>(
    registry: &'a PluginRegistry,
    plugin_id: &str,
    page_id: &str,
) -> Result<(&'a LoadedPlugin, &'a [String]), OpenError> {
    let plugin = registry.get(plugin_id).ok_or(OpenError::Unknown)?;
    let command = plugin
        .manifest
        .page_terminal(page_id)
        .ok_or(OpenError::Unknown)?;
    if !plugin.active() {
        return Err(OpenError::Inactive);
    }
    Ok((plugin, command))
}

/// Opens the page's view, whose input pane is read before another open can replace it. A view
/// that ended starts again, and with `restart` so does a running one; with `only_if_running`
/// nothing starts.
pub fn open(
    plugin_id: &str,
    page_id: &str,
    size: Option<(u16, u16)>,
    restart: bool,
    only_if_running: bool,
) -> Result<Opened, OpenError> {
    // The id names a lock file below.
    aoe_plugin_api::PluginId::new(plugin_id).map_err(|_| OpenError::Unknown)?;
    let mut may_run = lock();
    // Snapshot the command and its version before the update state can change.
    let publication = crate::session::try_acquire_storage_flock(
        &crate::session::get_app_dir()?,
        &super::install::publication_lock_name(plugin_id),
    )?;
    let (config, registry) = plugins_on_disk()?;
    let (plugin, command) = find(&registry, plugin_id, page_id)?;
    super::install::check_recovery_evidence()
        .context("plugin terminal view fenced pending manual recovery")?;
    let opened = |tmux_session, created, input_pane| Opened {
        tmux_session,
        created,
        input_pane,
        manifest_hash: plugin.manifest_hash.clone(),
    };
    let prefix = name_prefix()?;
    let name = session_name(&prefix, plugin_id, page_id);
    let pane = probe_pane(&name);
    let view = match pane {
        PaneProbe::Alive | PaneProbe::Dead => Some(view_named(&name)?),
        PaneProbe::Missing | PaneProbe::Unknown => None,
    };
    let reuse = match &view {
        Some(view) if pane == PaneProbe::Alive && !restart => {
            of_withdrawn(&prefix, &[view])?.is_empty()
        }
        _ => false,
    };
    match pane {
        PaneProbe::Alive if reuse => {
            let input_pane = input_pane(&name);
            if only_if_running && input_pane.is_none() {
                return Err(if crate::tmux::utils::pane_ended(&name) {
                    OpenError::NotRunning(crate::session::PaneNotRunning)
                } else {
                    anyhow::anyhow!("tmux did not answer").into()
                });
            }
            return Ok(opened(name, false, input_pane));
        }
        PaneProbe::Unknown => return Err(anyhow::anyhow!("tmux did not answer").into()),
        _ if only_if_running => return Err(OpenError::NotRunning(crate::session::PaneNotRunning)),
        _ => {}
    }
    let publication = publication
        .context("This plugin is being updated. Open its view again when the update finishes.")?;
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
    let command = launch_command(plugin, &program, &command[1..])?;
    // Accepted: a tmux error in `start` after this still leaves the page with no view.
    if let Some(view) = &view {
        stop(view)?;
    }
    *may_run = true;
    let version = (plugin.validation != ValidationState::Dev).then_some(&plugin.manifest.version);
    let version = serde_json::to_string(&version).context("naming the plugin's version")?;
    drop(publication);
    start(&name, &command, size, &config, Some(&version))?;
    tracing::info!(target: "plugin.host", plugin = plugin_id, page = page_id, "started plugin terminal view");
    let input_pane = input_pane(&name);
    Ok(opened(name, true, input_pane))
}

/// Updates replace the installed directory, so an asynchronous tmux launch must not just
/// resolve the same program path again under the old version's arguments.
#[cfg(unix)]
fn directory_id(dir: &std::path::Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(dir)?;
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

fn launch_command(plugin: &LoadedPlugin, program: &str, args: &[String]) -> Result<String> {
    let mut command = String::from("exec");
    // In-process test harnesses do not have the CLI's exec subcommand.
    #[cfg(unix)]
    if !crate::test_mode::on() {
        let app = crate::session::get_app_dir()?;
        let selected = plugin
            .dir
            .as_deref()
            .context("the plugin has no directory")?;
        let identity = directory_id(selected)?;
        let exe = std::env::current_exe()?;
        for word in [
            exe.to_str().context("AoE's path is not UTF-8")?,
            "__plugin-page-exec",
            app.to_str().context("AoE's data path is not UTF-8")?,
            plugin.id(),
            selected
                .to_str()
                .context("the plugin's path is not UTF-8")?,
            &identity,
        ] {
            command.push(' ');
            command.push_str(&shell_escape(word));
        }
    }
    #[cfg(not(unix))]
    let _ = plugin;
    for word in std::iter::once(program).chain(args.iter().map(String::as_str)) {
        command.push(' ');
        command.push_str(&shell_escape(word));
    }
    Ok(command)
}

#[doc(hidden)]
pub fn exec_view(args: &[std::ffi::OsString]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let [app, id, selected, expected, program, args @ ..] = args else {
            bail!("Incomplete terminal view command.");
        };
        let app = std::path::Path::new(app);
        let id = aoe_plugin_api::PluginId::new(id.to_str().context("Missing plugin id.")?)?;
        let id = id.as_str();
        let _publication = crate::session::try_acquire_storage_flock(
            app,
            &super::install::publication_lock_name(id),
        )?
        .context("This plugin is being updated. Open its view again when the update finishes.")?;
        if expected != std::ffi::OsStr::new(&directory_id(std::path::Path::new(selected))?) {
            bail!("This plugin changed before its view could start. Open the view again.");
        }
        // The lock's file descriptor is closed at exec, not before path lookup.
        Err(std::process::Command::new(program).args(args).exec().into())
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        bail!("Plugin terminal views are not supported on this platform.");
    }
}

fn start(
    name: &str,
    command: &str,
    size: Option<(u16, u16)>,
    config: &Config,
    version: Option<&str>,
) -> Result<()> {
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
    crate::tmux::theme_background::append_launch_args(&mut args, &target);
    append_session_kind_args(&mut args, &target, SessionKind::Page);
    if let Some(version) = version {
        args.extend([";", "set-option", "-t", &target, VERSION_OPTION, version].map(str::to_owned));
    }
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

fn stop(view: &View) -> Result<()> {
    let panes = run_tmux_command_with_timeout(crate::tmux::tmux_query_command().args([
        "list-panes",
        "-s",
        "-t",
        &view.id,
        "-F",
        "#{pid}|#{pane_dead}|#{pane_pid}",
    ]))?;
    let program = String::from_utf8_lossy(&panes.stdout)
        .lines()
        .next()
        .and_then(|pane| pane.strip_prefix(&view.server)?.strip_prefix("|0|"))
        .and_then(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 1 && i32::try_from(*pid).is_ok());
    if let Some(pid) = program {
        crate::process::kill_process_tree(pid);
    }
    let same_server = format!("#{{==:#{{pid}},{}}}", view.server);
    let kill = format!("kill-session -t '{}'", view.id);
    let output = crate::tmux::run_kill(crate::tmux::tmux_query_command().args([
        "if-shell",
        "-F",
        &same_server,
        &kill,
    ]))?;
    if output.status.success() {
        return Ok(());
    }
    // It may have ended already.
    match views(&name_prefix()?)? {
        Some(views)
            if !views
                .iter()
                .any(|v| v.server == view.server && v.id == view.id) =>
        {
            Ok(())
        }
        _ => bail!(
            "tmux could not stop the terminal view: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub struct Opened {
    pub tmux_session: String,
    pub created: bool,
    /// The pane to type into, missing when the program ended.
    pub input_pane: Option<crate::session::LegacyToolObservation>,
    /// The manifest that allowed the opening. A view that ran already can be of an earlier one.
    pub manifest_hash: String,
}

/// Name the tmux session of each page whose program runs, and mark those whose program ended.
/// Clients poll this, so it asks tmux only when a view may run.
pub fn mark_views(pages: &mut [TerminalPage]) {
    if !*lock() {
        return;
    }
    let Ok(prefix) = name_prefix() else { return };
    let Ok(Some(views)) = running_by_kind(SessionKind::Page, &prefix) else {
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
/// An update keeps its running view, which may hold text not sent yet, until the version that
/// started it is withdrawn.
pub fn stop_undeclared() {
    let mut may_run = lock();
    if !*may_run {
        return;
    }
    CLEANUP_DUE.store(true, Ordering::Relaxed);
    match try_stop_undeclared() {
        Ok(Some(found)) => {
            *may_run = found;
            CLEANUP_DUE.store(false, Ordering::Relaxed);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(target: "plugin.host", "could not clean up plugin terminal views: {error:#}")
        }
    }
}

/// For the followers, which look every minute: no caller of a cleanup tries it again itself.
pub(super) fn retry_due_cleanup() {
    if CLEANUP_DUE.load(Ordering::Relaxed) {
        stop_undeclared();
    }
}

/// Whether a view may be running, or `None` when this has to be tried again. They are listed before
/// the plugins are read, so one whose plugin was turned on in between isn't taken for undeclared.
fn try_stop_undeclared() -> Result<Option<bool>> {
    let prefix = name_prefix()?;
    let Some(running) = views(&prefix)? else {
        return Ok(None);
    };
    let running: Vec<&View> = running.iter().collect();
    if running.is_empty() {
        return Ok(Some(false));
    }
    // First, because an unreadable config must not keep the views of a withdrawn version.
    let gone = of_withdrawn(&prefix, &running)?;
    let mut done = stop_all(&gone);
    let running: Vec<&View> = running
        .into_iter()
        .filter(|view| !gone.iter().any(|g| g.name == view.name))
        .collect();
    // Asked twice: an update that ends while the config and the plugins are read can make an active
    // plugin look unapproved.
    let mut updating = false;
    let stale = undeclared(&prefix, &running, &mut updating)
        .and_then(|views| undeclared(&prefix, &views, &mut updating))?;
    done &= stop_all(&stale);
    // An update that is rolled back runs no cleanup of its own.
    Ok((done && !updating).then_some(true))
}

/// Whether every view could be stopped.
fn stop_all(views: &[&View]) -> bool {
    let mut done = true;
    for view in views {
        let name = &view.name;
        match stop(view) {
            Ok(()) => {
                tracing::info!(target: "plugin.host", session = name, "stopped plugin terminal view")
            }
            Err(error) => {
                done = false;
                tracing::warn!(target: "plugin.host", session = name, "could not stop plugin terminal view: {error:#}")
            }
        }
    }
    if !views.is_empty() {
        crate::tmux::refresh_session_cache();
    }
    done
}

/// The views among `running` that a withdrawn version started, whichever one is installed now.
/// A view of an earlier build names no version: it counts once any version of its plugin is
/// withdrawn, unless the plugin is a dev install. Without a readable config, also the views of a
/// plugin whose installed version is withdrawn, since their program may have started that one.
fn of_withdrawn<'a>(prefix: &str, running: &[&'a View]) -> Result<Vec<&'a View>> {
    let featured = super::featured::FeaturedIndex::load()?;
    let suspects: Vec<_> = featured
        .revoked()
        .flat_map(|(id, revoked)| {
            let plugin = plugin_prefix(prefix, id);
            running
                .iter()
                .filter(move |view| view.name.rsplit_once('_').is_some_and(|(p, _)| p == plugin))
                .map(move |view| (*view, id, revoked))
        })
        .collect();
    if suspects.is_empty() {
        return Ok(Vec::new());
    }
    let installed = super::lockfile::Lockfile::load().unwrap_or_default();
    // A readable config settles this in `undeclared`; an update writes the lockfile after it.
    let unreadable = Config::load().is_err();
    let installed_gone = |id: &str, revoked: &BTreeSet<String>| {
        let locked = installed.get(id).filter(|p| p.trust != "dev");
        unreadable && locked.is_some_and(|p| revoked.contains(&p.version))
    };
    Ok(suspects
        .into_iter()
        .filter(|(view, id, revoked)| match &view.version {
            Some(Some(version)) if revoked.contains(version) => true,
            Some(_) => installed_gone(id, revoked),
            None => installed.get(id).is_none_or(|p| p.trust != "dev"),
        })
        .map(|(view, ..)| view)
        .collect())
}

/// The views among `running` whose page no active plugin declares. Leaves out those of a plugin
/// being updated, and then sets `skipped`.
fn undeclared<'a>(prefix: &str, running: &[&'a View], skipped: &mut bool) -> Result<Vec<&'a View>> {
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
        .filter(|view| !declared.contains(&view.name))
        .filter(|view| {
            let updates = view
                .name
                .rsplit_once('_')
                .is_some_and(|(plugin, _)| updating.iter().any(|id| id == plugin));
            *skipped |= updates;
            !updates
        })
        .collect())
}

/// A running view of `plugin_id`'s page `board`, as an earlier build would leave it.
#[cfg(all(any(test, debug_assertions), unix))]
pub fn start_test_view(plugin_id: &str) -> crate::tmux::test_helpers::TmuxTestSession {
    let name = session_name(&name_prefix().unwrap(), plugin_id, "board");
    let session = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
    let config = Config::default();
    start(session.name(), "exec sleep 600", None, &config, None).unwrap();
    *lock() = true;
    session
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
        let config = Config::default();
        start(foreign.name(), "exec sleep 600", None, &config, None).unwrap();
        // Both hold `PANES`, so a tmux that hangs must not hang them.
        let bounded = crate::tmux::TMUX_COMMAND_EXECUTIONS.get();
        let _ = fork_probe::take();
        let probe = fork_probe::arm();
        let opened = open(ID, "board", Some((80, 24)), false, false).unwrap();
        let name = opened.tmux_session;
        let _session = TmuxTestSession::from_name(&name);
        assert!(opened.created);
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
        let seen = views(&name_prefix().unwrap()).unwrap().unwrap();
        std::fs::remove_file(&ran).unwrap();
        let again = open(ID, "board", None, true, false).unwrap();
        assert_eq!((&again.tmux_session, again.created), (&name, true));
        let second = input_pane(&name).unwrap();
        assert_ne!(second, first);
        // A pane still launching its shell would lose its program to the rename below.
        wait_for_program();
        // A cleanup that looked before the restart ends nothing now.
        assert!(stop_all(&seen.iter().collect::<Vec<_>>()));
        assert_eq!(input_pane(&name).unwrap(), second);
        // Nothing starts while an update holds the plugin's files.
        let lock = super::super::install::publication_lock_name(ID);
        let app_dir = crate::session::get_app_dir().unwrap();
        let updating = crate::session::try_acquire_storage_flock(&app_dir, &lock).unwrap();
        assert!(open(ID, "board", None, true, false).is_err());
        assert_eq!(input_pane(&name).unwrap(), second);
        drop(updating);

        // A restart that cannot start the program leaves the running one alone.
        std::fs::rename(bin.join("view"), bin.join("gone")).unwrap();
        assert!(open(ID, "board", None, true, false).is_err());
        assert_eq!(input_pane(&name).unwrap(), second);
        std::fs::rename(bin.join("gone"), bin.join("view")).unwrap();

        // An approved update to another command keeps the running view.
        install(&["bin/view", "new"], true, true);
        stop_undeclared();
        let again = open(ID, "board", None, false, false).unwrap();
        assert_eq!((&again.tmux_session, again.created), (&name, false));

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

    /// An earlier build recorded no version, so its view may run a withdrawn one.
    #[test]
    #[serial_test::serial]
    fn a_view_of_unknown_version_is_replaced_once_its_plugin_has_a_withdrawal() {
        require_tmux!();
        let home = crate::session::test_support::isolate_app_dir();
        install(&["bin/view"], true, true);
        let program = crate::plugin::plugins_dir()
            .unwrap()
            .join(ID)
            .join("bin/view");
        std::fs::write(&program, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        install(&["bin/view"], true, true);
        let index = home.path().join("featured.toml");
        let withdraw = |revoked: &str| {
            let entry =
                format!("[plugins.\"{ID}\"]\nsource = \"gh:acme/board\"\nversions = {{}}\n");
            std::fs::write(&index, format!("{entry}revoked = [{revoked}]\n")).unwrap();
        };
        withdraw("");
        let _featured = EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        let _view = start_test_view(ID);
        let created = || open(ID, "board", None, false, false).unwrap().created;
        assert!(!created());

        withdraw("\"0.9.0\"");
        let attached = open(ID, "board", None, false, true);
        assert!(matches!(attached, Err(OpenError::NotRunning(_))));
        assert!(created());
        assert!(!created(), "the new view names its version");

        // An update to 2.0.0 kept that view, and its program may have started 2.0.0 since.
        let lock = format!(
            "lock_version = 2\n[plugins.\"{ID}\"]\nsource = \"gh:acme/board\"\n\
             version = \"2.0.0\"\nmanifest_hash = \"\"\ntrust = \"featured\"\n"
        );
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::write(app_dir.join("plugins.lock"), lock).unwrap();
        std::fs::write(app_dir.join("config.toml"), "not toml").unwrap();
        let name = session_name(&name_prefix().unwrap(), ID, "board");
        stop_undeclared();
        assert_eq!(probe_pane(&name), PaneProbe::Alive);
        withdraw("\"2.0.0\"");
        stop_undeclared();
        assert_eq!(probe_pane(&name), PaneProbe::Missing);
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
        std::fs::create_dir(&old).unwrap();
        install_as(off, &["v"], false, true);
        // Not being updated: the other one is a plugin of its own.
        install_as(ID, &["v"], true, false);
        install_as(&format!("{ID}.bak"), &["v"], true, true);
        let view = start_test_view;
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
            let _path = EnvGuard::set(&[("PATH", &gone)]);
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

        // The follower stops a view that tmux errors kept, although its list already applies.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let apply = crate::plugin::featured_remote::apply_stored;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let left = view("acme.gone");
        let mut applied = Some(1);
        let tmux = home.path().join("tmux");
        let path = std::env::var("PATH").unwrap();
        for (failing, due) in [("list-panes", true), ("kill-session", false)] {
            let script = format!(
                "#!/bin/sh\ncase \"$*\" in *{failing}*) exit 1;; esac\nPATH='{path}' exec tmux \"$@\"\n"
            );
            std::fs::write(&tmux, script).unwrap();
            std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
            let shadowed = format!("{}:{path}", home.path().display());
            let _path = EnvGuard::set(&[("PATH", &shadowed)]);
            assert_eq!(runtime.block_on(apply(&mut applied)), due, "{failing}");
            assert_ne!(probe_pane(left.name()), PaneProbe::Missing, "{failing}");
        }
        assert!(!runtime.block_on(apply(&mut applied)));
        assert_eq!(probe_pane(left.name()), PaneProbe::Missing);

        // So does it once an update that kept a view is rolled back.
        assert_eq!(probe_pane(updating.name()), PaneProbe::Alive);
        std::fs::remove_dir(&old).unwrap();
        assert!(!runtime.block_on(apply(&mut applied)));
        assert_eq!(probe_pane(updating.name()), PaneProbe::Missing);

        // A withdrawal ends only its own view while the config cannot be read, also without a
        // worker host and when a reload already took the plugin out of the registry.
        let index = home.path().join("featured.toml");
        let entry = format!("[plugins.\"{ID}\"]\nsource = \"gh:acme/board\"\nversions = {{}}\n");
        std::fs::write(&index, entry + "revoked = [\"1.0.0\"]\n").unwrap();
        let _featured = EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        let lock = format!(
            "lock_version = 2\n[plugins.\"{ID}\"]\nsource = \"gh:acme/board\"\n\
             version = \"1.0.0\"\nmanifest_hash = \"\"\ntrust = \"featured\"\n"
        );
        let app_dir = crate::session::get_app_dir().unwrap();
        std::fs::write(app_dir.join("plugins.lock"), lock).unwrap();
        crate::plugin::reload_registry();
        let other = view("acme.gone");
        std::fs::write(app_dir.join("config.toml"), "not toml").unwrap();
        assert!(runtime.block_on(apply(&mut Some(1))));
        assert_eq!(probe_pane(updated.name()), PaneProbe::Missing);
        assert_eq!(probe_pane(other.name()), PaneProbe::Alive);
    }
}
