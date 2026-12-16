//! Resolving an agent name to a command: aoe's own copy of an adapter it
//! pins, else PATH and the node-version-manager dirs.

/// A resolved agent binary plus the dirs to prepend to the child's PATH, so
/// the adapter's own `node` / `npx` subprocesses resolve against the same
/// install.
pub struct ResolvedAgentCommand {
    pub path: std::path::PathBuf,
    pub prepend_paths: Vec<std::path::PathBuf>,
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

/// An adapter aoe pins runs only from its own installed copy, never from PATH,
/// so the version aoe tested is the one that starts. Anything else resolves
/// from PATH, then the node-version-manager dirs (#1048). Uncached, so an
/// `nvm use` after daemon start takes effect immediately.
pub fn resolve_agent_command(
    command: &str,
    app_dir: Option<&std::path::Path>,
) -> Result<ResolvedAgentCommand, Unresolved> {
    if !is_bare_command(command) {
        return Err(Unresolved::NotBare);
    }
    if crate::acp::adapters::is_bundled(command) {
        if let Some(dir) = crate::acp::adapters::prebuilt_dir() {
            let path = dir.join(command);
            return match path.is_file() {
                true => Ok(ResolvedAgentCommand {
                    path,
                    prepend_paths: vec![dir],
                }),
                false => Err(Unresolved::NotInstalled),
            };
        }
        return match app_dir {
            Some(dir) if crate::acp::adapters::installation_is_current(dir, command) => {
                let path = crate::acp::adapters::bundled_adapter_bin(dir, command)
                    .ok_or(Unresolved::NotInstalled)?;
                bundled_resolution(path, dir, command)
            }
            _ => Err(Unresolved::NotInstalled),
        };
    }
    let path = find_agent_binary(command).ok_or(Unresolved::NotFound)?;
    let dir = path.parent().map(std::path::Path::to_path_buf);
    Ok(ResolvedAgentCommand {
        path,
        prepend_paths: dir.into_iter().collect(),
    })
}

/// The pinned adapter a host Session runs from aoe's own install. A sandbox
/// runs its image's copy, and a prebuilt dir replaces the install.
fn host_pinned_adapter(config: &super::SpawnConfig) -> Option<&'static str> {
    let sandboxed = config
        .sandbox_info
        .as_ref()
        .is_some_and(|info| info.enabled);
    if sandboxed || crate::acp::adapters::prebuilt_dir().is_some() {
        return None;
    }
    crate::acp::adapters::lookup(&config.spec.command).map(|adapter| adapter.binary)
}

fn setup_error(adapter: &str, error: impl std::fmt::Display) -> super::AcpError {
    super::AcpError::AdapterSetup {
        adapter: adapter.to_string(),
        message: error.to_string(),
    }
}

/// Point a pinned adapter at the user's agent CLI: aoe's install omits the
/// copy the adapter would bundle.
pub fn inject_agent_cli_env(config: &mut super::SpawnConfig) -> Result<(), super::AcpError> {
    let Some(binary) = host_pinned_adapter(config) else {
        return Ok(());
    };
    // The inherited layer is applied before `host_environment`, which outranks it.
    let environment: Vec<(String, String)> = super::spawn::inherited_host_env_pairs(config)
        .into_iter()
        .chain(config.host_environment.iter().cloned())
        .collect();
    let cli =
        crate::acp::adapters::agent_cli_env(binary, &environment).map_err(|error| match error {
            crate::acp::adapters::AdapterError::AgentCliMissing { display_name, .. } => {
                super::AcpError::AgentCliMissing {
                    agent: display_name.to_string(),
                    message: error.to_string(),
                }
            }
            error => setup_error(binary, error),
        })?;
    if let Some((key, path)) = cli {
        if !environment.iter().any(|(k, _)| k == key) {
            let value = path.to_string_lossy().into_owned();
            config.host_environment.push((key.to_string(), value));
        }
    }
    Ok(())
}

/// The pinned adapter to install before this Session starts: missing or
/// predating this build, with `acp.auto_install_adapters` on.
pub async fn adapter_needing_setup(config: &super::SpawnConfig) -> Option<&'static str> {
    let binary = host_pinned_adapter(config)?;
    tokio::task::spawn_blocking(move || {
        let app_dir = crate::session::get_app_dir().ok()?;
        let wanted = !crate::acp::adapters::runtime_is_ready(&app_dir, binary)
            && crate::session::Config::load_or_warn()
                .acp
                .auto_install_adapters;
        wanted.then_some(binary)
    })
    .await
    .ok()
    .flatten()
}

pub async fn install_pinned_adapter(binary: &'static str) -> Result<(), super::AcpError> {
    const SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
    let app_dir = crate::session::get_app_dir().map_err(|e| setup_error(binary, e))?;
    crate::acp::adapters::ensure(&app_dir, binary, Some(SETUP_TIMEOUT))
        .await
        .map_err(|e| match e {
            // A retry or doctor keeps the same override, so name it as spawn does.
            crate::acp::adapters::AdapterError::NodeTooOld { .. }
            | crate::acp::adapters::AdapterError::Node(crate::acp::node::NodeError::TooOld {
                ..
            }) if super::errors::node_overridden() => {
                super::AcpError::node_override_too_old(binary)
            }
            e => setup_error(binary, e),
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
    command: &str,
) -> Result<ResolvedAgentCommand, Unresolved> {
    let sources = crate::acp::adapters::ships_sources(command);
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
        prepend_paths: path
            .parent()
            .map(std::path::Path::to_path_buf)
            .into_iter()
            .chain(node_bin)
            .collect(),
        path,
    })
}

/// Escape hatch for a test that pins `PATH` to prove a bare command is installed nowhere: the
/// scan below also reads fixed directories `PATH` cannot hide.
#[cfg(test)]
static SKIP_FIXED_SEARCH_DIRS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Hides the fixed directories for the guard's lifetime; see [`SKIP_FIXED_SEARCH_DIRS`].
#[cfg(test)]
pub(crate) struct SkipFixedSearchDirs(bool);

#[cfg(test)]
impl Drop for SkipFixedSearchDirs {
    fn drop(&mut self) {
        SKIP_FIXED_SEARCH_DIRS.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn skip_fixed_search_dirs() -> SkipFixedSearchDirs {
    SkipFixedSearchDirs(SKIP_FIXED_SEARCH_DIRS.swap(true, std::sync::atomic::Ordering::Relaxed))
}

/// Node bin dirs the adapter is likely installed into. First hit wins.
pub(super) fn node_search_dirs() -> Vec<std::path::PathBuf> {
    #[cfg(test)]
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

    /// The agent CLI comes from the configured layer, then the inherited one, then a PATH
    /// lookup; only a looked-up path is injected.
    /// Setup keeps a too-old `AOE_ACP_NODE` typed: neither Retry nor doctor replaces it.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn setup_names_a_node_override_that_is_too_old() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("node");
        std::fs::write(&node, "#!/bin/sh\necho v10.0.0\n").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env =
            crate::session::test_support::isolate_home(dir.path()).and_set("AOE_ACP_NODE", &node);
        match super::install_pinned_adapter("claude-agent-acp").await {
            Err(super::super::AcpError::AdapterUnavailable { reason, .. }) => assert_eq!(
                reason,
                crate::acp::state::AdapterUnavailable::NodeOverrideTooOld
            ),
            other => panic!("expected the override cause, got {other:?}"),
        }
    }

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

        let resolved = resolve_agent_command("aoe-test-resolver-fake", None).unwrap();
        assert_eq!(
            resolved.path,
            path_dir.path().join("aoe-test-resolver-fake")
        );
        assert_eq!(
            resolve_agent_command("aoe-definitely-not-installed", None).err(),
            Some(Unresolved::NotFound)
        );
        for command in ["/usr/local/bin/claude-agent-acp", "${aoe_data_dir}/x"] {
            assert_eq!(
                resolve_agent_command(command, Some(app.path())).err(),
                Some(Unresolved::NotBare)
            );
        }

        assert_eq!(
            resolve_agent_command(pinned, Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a PATH copy never stands in for the pinned one"
        );
        touch_bin(app.path(), pinned);
        assert_eq!(
            resolve_agent_command(pinned, Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a copy without this build's digest is stale"
        );
        write_digest(app.path(), pinned);
        let resolved = resolve_agent_command(pinned, Some(app.path())).unwrap();
        assert!(resolved.path.starts_with(app.path()));

        let _prebuilt = crate::session::test_support::EnvGuard::set(&[(
            "AOE_ACP_ADAPTERS_DIR",
            path_dir.path(),
        )]);
        let resolved = resolve_agent_command(pinned, Some(app.path())).unwrap();
        assert_eq!(resolved.path, path_dir.path().join(pinned));
        assert_eq!(
            resolve_agent_command("codex-acp", Some(app.path())).err(),
            Some(Unresolved::NotInstalled),
            "a prebuilt dir replaces aoe's install for every pinned adapter"
        );
    }
}
