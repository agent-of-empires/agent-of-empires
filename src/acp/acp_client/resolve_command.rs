//! Resolving an agent name to a command: aoe's own copy of an adapter it
//! pins, else PATH and the node-version-manager dirs.

/// A resolved agent binary plus the dirs to prepend to the child's PATH, so
/// the adapter's own `node` / `npx` subprocesses resolve against the same
/// install.
pub struct ResolvedAgentCommand {
    pub path: std::path::PathBuf,
    pub prepend_paths: Vec<std::path::PathBuf>,
    /// The version dir of aoe's own install the binary runs from, which the
    /// runner leases.
    pub version_dir: Option<std::path::PathBuf>,
}

/// Why an agent command did not resolve to a binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// A path or a `${placeholder}`, which resolves elsewhere.
    NotBare,
    NotFound,
    /// An adapter aoe pins whose copy is missing or predates this build.
    NotInstalled,
    /// An in-tree adapter whose sources the resolved Node cannot run.
    NodeTooOld,
}

/// An adapter aoe installs (core's pinned ones, a plugin's declared one) runs
/// only from its own installed copy, never from PATH, so the version installed
/// is the one that starts. Anything else resolves from PATH, then the
/// node-version-manager dirs (#1048). Uncached, so an `nvm use` after daemon
/// start takes effect immediately.
pub fn resolve_agent_command(
    spec: &crate::acp::AgentSpec,
    app_dir: Option<&std::path::Path>,
) -> Result<ResolvedAgentCommand, Unresolved> {
    use crate::acp::adapters::AdapterRef;
    let command = spec.command.as_str();
    if !is_bare_command(command) {
        return Err(Unresolved::NotBare);
    }
    let Some(adapter) = spec.adapter_ref() else {
        let path = find_agent_binary(command).ok_or(Unresolved::NotFound)?;
        let dir = path.parent().map(std::path::Path::to_path_buf);
        return Ok(ResolvedAgentCommand {
            path,
            prepend_paths: dir.into_iter().collect(),
            version_dir: None,
        });
    };
    if let (AdapterRef::Core(_), Some(dir)) = (&adapter, crate::acp::adapters::prebuilt_dir()) {
        let path = dir.join(command);
        return match path.is_file() {
            true => Ok(ResolvedAgentCommand {
                path,
                prepend_paths: vec![dir],
                version_dir: None,
            }),
            false => Err(Unresolved::NotInstalled),
        };
    }
    let dir = app_dir.ok_or(Unresolved::NotInstalled)?;
    let path = adapter.installed_bin(dir).ok_or(Unresolved::NotInstalled)?;
    bundled_resolution(path, dir, &adapter)
}

/// The adapter a host Session runs from aoe's own install. A sandbox runs its
/// image's copy, and a prebuilt dir replaces core's install.
fn host_pinned_adapter(config: &super::SpawnConfig) -> Option<crate::acp::adapters::AdapterRef> {
    let sandboxed = config
        .sandbox_info
        .as_ref()
        .is_some_and(|info| info.enabled);
    if sandboxed {
        return None;
    }
    config.spec.adapter_ref().filter(|adapter| {
        matches!(adapter, crate::acp::adapters::AdapterRef::Plugin(_))
            || crate::acp::adapters::prebuilt_dir().is_none()
    })
}

fn setup_error(
    adapter: &crate::acp::adapters::AdapterRef,
    error: impl std::fmt::Display,
) -> super::AcpError {
    super::AcpError::AdapterSetup {
        adapter: adapter.binary().to_string(),
        repair: adapter.install_command(),
        message: error.to_string(),
    }
}

/// Point a pinned adapter at the user's agent CLI: aoe's install omits the
/// copy the adapter would bundle.
pub fn inject_agent_cli_env(config: &mut super::SpawnConfig) -> Result<(), super::AcpError> {
    if let Some(pair) = derived_agent_cli_env(config)? {
        config.host_environment.push(pair);
    }
    Ok(())
}

/// The variable [`inject_agent_cli_env`] adds, without adding it; `None` when the adapter
/// drives no CLI or either env layer already sets it.
pub fn derived_agent_cli_env(
    config: &super::SpawnConfig,
) -> Result<Option<(String, String)>, super::AcpError> {
    let Some(adapter) = host_pinned_adapter(config) else {
        return Ok(None);
    };
    let Some(cli) = adapter.agent_cli() else {
        return Ok(None);
    };
    // The inherited layer is applied before `host_environment`, which outranks it.
    let environment: Vec<(String, String)> = super::spawn::inherited_host_env_pairs(config)
        .into_iter()
        .chain(config.host_environment.iter().cloned())
        .collect();
    let (key, path) = crate::acp::adapters::agent_cli_env(&cli, &environment, &config.cwd)
        .map_err(|error| match error {
            crate::acp::adapters::AdapterError::AgentCliMissing {
                ref display_name, ..
            } => super::AcpError::AgentCliMissing {
                agent: display_name.clone(),
                message: error.to_string(),
            },
            error => setup_error(&adapter, error),
        })?;
    if environment.iter().any(|(k, _)| *k == key) {
        return Ok(None);
    }
    Ok(Some((key, path.to_string_lossy().into_owned())))
}

/// The final check before a process starts: it runs the plugin row its setup admitted,
/// every field of it, or none. A plugin adapter that no row admitted, or whose row is gone,
/// refuses, so a removed or disabled plugin's command never starts.
pub fn check_admitted_plugin_adapter(
    config: &mut super::SpawnConfig,
) -> Result<(), super::AcpError> {
    let Some(admitted) = config.admitted.as_deref() else {
        return match config.spec.plugin_adapter.as_ref() {
            Some(adapter) => Err(super::AcpError::AdapterDefinitionChanged {
                plugin_id: adapter.plugin_id.clone(),
            }),
            None => Ok(()),
        };
    };
    let registry = crate::acp::agent_registry::AgentRegistry::with_defaults();
    match registry.current_row(admitted) {
        Some(current) if current == admitted => Ok(()),
        _ => Err(admitted.definition_changed()),
    }
}

/// The adapter to install before this Session starts: missing or predating
/// this build, with `acp.auto_install_adapters` on.
pub async fn adapter_needing_setup(
    config: &super::SpawnConfig,
) -> Option<crate::acp::adapters::AdapterRef> {
    let adapter = host_pinned_adapter(config)?;
    tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().ok()?;
        let wanted = !adapter.runtime_is_ready(&app_dir)
            && crate::session::Config::load_or_warn()
                .acp
                .auto_install_adapters;
        wanted.then_some(adapter)
    })
    .await
    .ok()
    .flatten()
}

pub async fn install_pinned_adapter(
    adapter: &crate::acp::adapters::AdapterRef,
) -> Result<(), super::AcpError> {
    const SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
    let binary = adapter.binary();
    let app_dir = crate::session::get_app_dir().map_err(|e| setup_error(adapter, e))?;
    crate::acp::adapters::ensure(&app_dir, adapter, Some(SETUP_TIMEOUT))
        .await
        .map_err(|e| match e {
            // A retry or doctor keeps the same override, so name it as spawn does.
            crate::acp::adapters::AdapterError::NodeTooOld { .. }
            | crate::acp::adapters::AdapterError::Node(crate::acp::node::NodeError::TooOld {
                ..
            }) if super::errors::node_overridden() => {
                super::AcpError::node_override_too_old(binary)
            }
            // Neither a Retry nor doctor installs files that changed since the approval. The
            // registry predates the change, so every surface learns of it from the reload.
            crate::acp::adapters::AdapterError::NotApproved(reason) => {
                let crate::acp::adapters::AdapterRef::Plugin(plugin) = adapter else {
                    return setup_error(adapter, reason);
                };
                tracing::warn!(target: "acp.adapters", plugin = %plugin.plugin_id, %reason, "plugin adapter install refused");
                if let Err(error) = crate::plugin::reload_registry_if_config_reads() {
                    tracing::warn!(target: "acp.adapters", %error, "plugin registry not reloaded");
                }
                super::AcpError::Spawn(crate::acp::adapters::files_not_approved(&plugin.plugin_id))
            }
            e => setup_error(adapter, e),
        })
}

/// A bare binary on PATH, else in a node-version-manager or user bin dir the
/// Daemon's PATH, frozen at its launch, may lack.
pub fn find_agent_binary(binary: &str) -> Option<std::path::PathBuf> {
    which::which(binary).ok().or_else(|| {
        node_search_dirs()
            .into_iter()
            .map(|dir| dir.join(binary))
            .find(|candidate| candidate.is_file())
    })
}

/// A plain name to look up, as opposed to a path or a `${placeholder}`.
pub fn is_bare_command(command: &str) -> bool {
    !(command.contains('/') || command.contains('\\') || command.contains("${"))
}

/// Whether a bare `command` is on the PATH the adapter is launched with: the
/// last `PATH` in `agent_environment`, else `inherited_path`, searched from
/// `cwd` so relative entries such as `node_modules/.bin` resolve against the
/// project, as they do for the spawned adapter.
pub fn on_agent_path(
    command: &str,
    cwd: &std::path::Path,
    agent_environment: &[(String, String)],
    inherited_path: Option<&std::ffi::OsStr>,
) -> bool {
    agent_environment
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, path)| std::ffi::OsStr::new(path))
        .or(inherited_path)
        .is_some_and(|path| which::which_in(command, Some(path), cwd).is_ok())
}

/// The npm `.bin` shim is `#!/usr/bin/env node`, so the interpreter must also
/// be reachable: add the Node aoe uses for the adapter to the child PATH.
fn bundled_resolution(
    path: std::path::PathBuf,
    app_dir: &std::path::Path,
    adapter: &crate::acp::adapters::AdapterRef,
) -> Result<ResolvedAgentCommand, Unresolved> {
    let sources = adapter.ships_sources();
    let version_dir = adapter.version_dir(app_dir);
    let node = crate::acp::node::resolve_for("", app_dir, sources);
    if sources
        && !node
            .as_ref()
            .is_ok_and(|n| crate::acp::node::supports_strip_types(&n.version))
    {
        return Err(Unresolved::NodeTooOld);
    }
    let node_bin = node
        .ok()
        .and_then(|node| node.path.parent().map(std::path::Path::to_path_buf));
    Ok(ResolvedAgentCommand {
        prepend_paths: version_dir
            .iter()
            .map(|dir| dir.join("node_modules").join(".bin"))
            .chain(node_bin)
            .collect(),
        path,
        version_dir,
    })
}

/// Escape hatch for a test that pins `PATH` to prove a bare command is installed nowhere: the
/// scan below also reads fixed directories `PATH` cannot hide.
#[cfg(any(test, debug_assertions))]
static SKIP_FIXED_SEARCH_DIRS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Hides the fixed directories for the guard's lifetime; see [`SKIP_FIXED_SEARCH_DIRS`].
#[cfg(any(test, debug_assertions))]
pub struct SkipFixedSearchDirs(bool);

#[cfg(any(test, debug_assertions))]
impl Drop for SkipFixedSearchDirs {
    fn drop(&mut self) {
        SKIP_FIXED_SEARCH_DIRS.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(any(test, debug_assertions))]
pub fn skip_fixed_search_dirs() -> SkipFixedSearchDirs {
    SkipFixedSearchDirs(SKIP_FIXED_SEARCH_DIRS.swap(true, std::sync::atomic::Ordering::Relaxed))
}

/// Node bin dirs the adapter is likely installed into. First hit wins.
pub(super) fn node_search_dirs() -> Vec<std::path::PathBuf> {
    #[cfg(any(test, debug_assertions))]
    if SKIP_FIXED_SEARCH_DIRS.load(std::sync::atomic::Ordering::Relaxed) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        // nvm: `~/.nvm/versions/node/v<ver>/bin/<binary>`
        push_subdirs(&mut out, &home.join(".nvm/versions/node"), "bin");
        // fnm: `~/.fnm/node-versions/v<ver>/installation/bin/<binary>`
        push_subdirs(
            &mut out,
            &home.join(".fnm/node-versions"),
            "installation/bin",
        );
        // mise: `~/.local/share/mise/installs/node/<ver>/bin/<binary>`
        push_subdirs(
            &mut out,
            &home.join(".local/share/mise/installs/node"),
            "bin",
        );
        // asdf: `~/.asdf/installs/nodejs/<ver>/bin/<binary>`
        push_subdirs(&mut out, &home.join(".asdf/installs/nodejs"), "bin");
        // Volta + user-scoped npm prefixes
        out.push(home.join(".volta/bin"));
        out.push(home.join(".npm-global/bin"));
        out.push(home.join(".local/bin"));
        out.push(home.join("bin"));
    }
    out.push(std::path::PathBuf::from("/usr/local/bin"));
    out.push(std::path::PathBuf::from("/opt/homebrew/bin"));
    out.push(std::path::PathBuf::from("/usr/bin"));
    out
}

fn push_subdirs(out: &mut Vec<std::path::PathBuf>, root: &std::path::Path, leaf: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let bin = entry.path().join(leaf);
        if bin.is_dir() {
            out.push(bin);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn inject_agent_cli_env_keeps_an_override_from_either_layer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        crate::session::test_support::write_stub_adapter(&bin, "codex");
        let _env = crate::session::test_support::isolate_home(tmp.path())
            .and_set("PATH", &bin)
            .and_set("CODEX_PATH", "/opt/inherited/codex");
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        let _fixed = skip_fixed_search_dirs();
        let injected = |inherit: bool, configured: &[(&str, &str)]| {
            crate::session::config::update_config(|c| c.session.inherit_host_environment = inherit)
                .unwrap();
            let mut config =
                super::super::test_helpers::reset_fake_spawn_config(&bin.join("codex"), tmp.path());
            config.spec.command = "codex-acp".into();
            config.host_environment = configured
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let before = config.host_environment.len();
            inject_agent_cli_env(&mut config).unwrap();
            config.host_environment[before..].to_vec()
        };
        assert_eq!(injected(true, &[]), [], "inherited CODEX_PATH is kept");
        assert_eq!(injected(true, &[("CODEX_PATH", "/opt/configured")]), []);
        assert_eq!(
            injected(false, &[]),
            [(
                "CODEX_PATH".to_string(),
                bin.join("codex").display().to_string()
            )],
            "without passthrough the CLI is looked up"
        );
    }

    /// A pinned adapter starts only from aoe's current copy, even with a copy
    /// on PATH; anything else resolves from PATH (#1048: also without an app dir).
    #[test]
    #[serial_test::serial]
    fn resolve_agent_command_cases() {
        use crate::acp::adapters::test_fixtures::{touch_bin, write_digest};
        let path_dir = tempfile::TempDir::new().unwrap();
        for name in ["claude-agent-acp", "aoe-test-resolver-fake"] {
            let bin = path_dir.path().join(name);
            std::fs::write(&bin, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", path_dir.path())]);
        let app = tempfile::TempDir::new().unwrap();
        let pinned = "claude-agent-acp";
        let spec = |command: &str| crate::acp::AgentSpec {
            command: command.into(),
            args: Vec::new(),
            description: String::new(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        };

        let resolved = resolve_agent_command(&spec("aoe-test-resolver-fake"), None).unwrap();
        assert_eq!(
            resolved.path,
            path_dir.path().join("aoe-test-resolver-fake")
        );
        assert_eq!(
            resolve_agent_command(&spec("aoe-definitely-not-installed"), None).err(),
            Some(Unresolved::NotFound)
        );
        for command in ["/usr/local/bin/claude-agent-acp", "${aoe_data_dir}/x"] {
            assert_eq!(
                resolve_agent_command(&spec(command), Some(app.path())).err(),
                Some(Unresolved::NotBare)
            );
        }

        assert_eq!(
            resolve_agent_command(&spec(pinned), Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a PATH copy never stands in for the pinned one"
        );
        touch_bin(app.path(), pinned);
        assert_eq!(
            resolve_agent_command(&spec(pinned), Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a copy without this build's digest is stale"
        );
        write_digest(app.path(), pinned);
        let resolved = resolve_agent_command(&spec(pinned), Some(app.path())).unwrap();
        assert!(resolved.path.starts_with(app.path()));

        let _prebuilt = crate::session::test_support::EnvGuard::set(&[(
            "AOE_ACP_ADAPTERS_DIR",
            path_dir.path(),
        )]);
        let resolved = resolve_agent_command(&spec(pinned), Some(app.path())).unwrap();
        assert_eq!(resolved.path, path_dir.path().join(pinned));
        assert_eq!(
            resolve_agent_command(&spec("codex-acp"), Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a prebuilt dir replaces aoe's install for every pinned adapter"
        );
    }
}
