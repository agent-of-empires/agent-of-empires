//! Plugin registry, installation, contributions, discovery, and worker host.

mod agent_definition;
pub mod agent_integration;
pub mod ask_user;
pub mod auto_update;
pub mod bundled_agents;
pub mod changelog;
pub mod companion_extension;
pub mod contributions;
pub mod discover;
mod execution;
pub(crate) const EXECUTION_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(2 * 60 * 60);
pub mod featured;
pub mod featured_remote;
pub mod fetch;
pub mod install;
pub use aoe_plugin_api::integrity;
pub mod lockfile;
pub mod registry;
pub mod source;
pub mod update_check;
pub mod view;
pub mod worker_logs;

pub mod automation_policy;
pub mod host;
pub mod host_api;
pub mod mcp_rewrite;
pub mod mcp_serve;
pub mod message_keys;
pub mod page_folder;
pub mod page_search;
pub mod page_terminal;
pub mod phone_push;
pub mod protocol;
pub mod provider_call;
pub mod run_files;
pub mod sandbox;
pub mod session_rpc;
pub mod suggestions;
pub mod suggestions_rpc;
pub mod ui_state;
pub mod worker_call;
pub mod worker_requests;

pub mod launch;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Context;

pub fn plugins_dir() -> anyhow::Result<PathBuf> {
    Ok(plugins_dir_in(&crate::session::get_app_dir()?))
}

pub fn plugins_dir_in(app_dir: &std::path::Path) -> PathBuf {
    app_dir.join("plugins")
}

static REMOTE_EXPOSURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by `aoe serve --remote`; dev plugins then refuse to spawn workers.
pub fn set_remote_exposure() {
    REMOTE_EXPOSURE.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn remote_exposure() -> bool {
    REMOTE_EXPOSURE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Remote exposure on until drop; hold it inside a serial test.
#[cfg(any(test, debug_assertions))]
pub struct RemoteExposureGuard;

#[cfg(any(test, debug_assertions))]
impl RemoteExposureGuard {
    pub fn new() -> Self {
        set_remote_exposure();
        Self
    }
}

#[cfg(any(test, debug_assertions))]
impl Default for RemoteExposureGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for RemoteExposureGuard {
    fn drop(&mut self) {
        REMOTE_EXPOSURE.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) type NodeEnv = Vec<(&'static str, std::ffi::OsString)>;

fn resolve_node() -> anyhow::Result<crate::acp::node::ResolvedNode> {
    let config = crate::session::Config::load_or_warn();
    let app_dir = crate::session::get_app_dir()?;
    let node = crate::acp::node::resolve(&config.acp.node_path, &app_dir)?;
    // Builds and workers run in their own cwd, so a relative or bare path must not reach them.
    let path = absolute_node_path(&node.path, std::env::var_os("PATH"))
        .with_context(|| format!("no absolute path for Node at {}", node.path.display()))?;
    Ok(crate::acp::node::ResolvedNode { path, ..node })
}

fn absolute_node_path(
    path: &std::path::Path,
    search: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if path.components().count() == 1 {
        which::which_in(path, search, std::env::current_dir().ok()?).ok()
    } else {
        std::path::absolute(path).ok()
    }
}

/// Whether installing or launching `manifest` runs a build step or a non-system worker.
pub(crate) fn needs_node(manifest: &aoe_plugin_api::PluginManifest) -> bool {
    match &manifest.runtime {
        Some(aoe_plugin_api::RuntimeSpec::Command { build, system, .. }) => {
            !build.is_empty() || !system
        }
        _ => false,
    }
}

/// `AOE_NODE` plus a `PATH` led by that node's directory, for build steps and
/// workers. Empty when no Node resolves.
pub(crate) fn node_env() -> NodeEnv {
    match resolve_node() {
        Ok(node) => node_env_for(&node.path),
        Err(error) => {
            tracing::warn!(target: "plugin", %error, "no Node for plugins");
            NodeEnv::new()
        }
    }
}

fn node_env_for(node: &std::path::Path) -> NodeEnv {
    let mut env = vec![("AOE_NODE", node.as_os_str().to_owned())];
    if let Some(bin_dir) = node.parent() {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(bin_dir.to_path_buf()).chain(std::env::split_paths(&inherited));
        match std::env::join_paths(dirs) {
            Ok(path) => env.push(("PATH", path)),
            Err(error) => {
                tracing::warn!(target: "plugin", %error, node = %node.display(), "cannot put the Node directory on PATH");
                return NodeEnv::new();
            }
        }
    }
    env
}

/// Download the pinned Node when nothing resolves, so a build step that needs
/// it can run on a machine without a system Node.
pub(crate) async fn ensure_node() {
    if tokio::task::spawn_blocking(resolve_node)
        .await
        .is_ok_and(|node| node.is_ok())
    {
        return;
    }
    let Ok(app_dir) = crate::session::get_app_dir() else {
        return;
    };
    if let Err(error) = crate::acp::node::download(&app_dir, None).await {
        tracing::warn!(target: "plugin.install", %error, "bundled Node download failed");
    }
}

pub use registry::{LoadedPlugin, PluginRegistry};
pub use view::PluginView;

pub(crate) trait RwLockSafe<T> {
    fn read_safe(&self) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_safe(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T> RwLockSafe<T> for RwLock<T> {
    fn read_safe(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write_safe(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

static REGISTRY: RwLock<Option<Arc<PluginRegistry>>> = RwLock::new(None);
static REGISTRY_RELOAD: std::sync::Mutex<()> = std::sync::Mutex::new(());
static REGISTRY_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RELOAD_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn take_registry_reload_request() -> bool {
    RELOAD_PENDING.swap(false, std::sync::atomic::Ordering::Relaxed)
}

fn request_registry_reload() {
    RELOAD_PENDING.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn bump_registry_revision() {
    REGISTRY_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Changes whenever the Daemon replaces its plugin registry, so Clients can refresh values
/// derived from plugin declarations even when no UI entry changes.
pub fn registry_revision() -> u64 {
    REGISTRY_REVISION.load(std::sync::atomic::Ordering::SeqCst)
}

/// Keeps the registry, and so [`registry_revision`], from changing while held.
pub fn hold_registry() -> std::sync::RwLockReadGuard<'static, Option<Arc<PluginRegistry>>> {
    REGISTRY.read_safe()
}

pub fn registry() -> Arc<PluginRegistry> {
    if let Some(reg) = REGISTRY.read_safe().as_ref() {
        return reg.clone();
    }
    let _reload = REGISTRY_RELOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(reg) = REGISTRY.read_safe().clone() {
        return reg;
    }
    reload_or_keep()
}

pub fn active_plugin_themes() -> Vec<(String, PathBuf)> {
    let reg = registry();
    let active: Vec<&LoadedPlugin> = reg.active().collect();
    contributions::active_themes(&active)
}

pub fn reload_registry() -> Arc<PluginRegistry> {
    let _reload = REGISTRY_RELOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    reload_or_keep()
}

/// Reloads from settled storage. A deferred attempt still applies authenticated withdrawals.
pub fn reload_registry_if_config_reads() -> anyhow::Result<Arc<PluginRegistry>> {
    try_reload_registry()?
        .context("a plugin publication is still settling; registry reload deferred")
}

fn try_reload_registry() -> anyhow::Result<Option<Arc<PluginRegistry>>> {
    let _reload = REGISTRY_RELOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    reload_locked()
}

fn reload_or_keep() -> Arc<PluginRegistry> {
    match reload_locked() {
        Ok(Some(registry)) => registry,
        result => {
            if let Err(error) = result {
                tracing::warn!(target: "plugin.host", %error, "plugin registry reload remains pending");
            }
            REGISTRY
                .read_safe()
                .as_ref()
                .expect("retained snapshot")
                .clone()
        }
    }
}

// The reload mutex serializes publication, but must never wait for the installer.
fn reload_locked() -> anyhow::Result<Option<Arc<PluginRegistry>>> {
    match install::try_registry_snapshot() {
        Ok(Some(_snapshot)) => load_and_publish().map(Some),
        Ok(None) => {
            retain_registry(false);
            Ok(None)
        }
        Err(error) => {
            retain_registry(install::is_fenced(&error));
            Err(error)
        }
    }
}

// Called by the writer with the snapshot lock held, after the tree and metadata settle.
fn reload_after_publication() -> anyhow::Result<Arc<PluginRegistry>> {
    let _reload = REGISTRY_RELOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    load_and_publish()
}

fn load_and_publish() -> anyhow::Result<Arc<PluginRegistry>> {
    let snapshot = crate::session::Config::load().and_then(|config| {
        let index = featured::FeaturedIndex::load()?;
        Ok(PluginRegistry::load_with_index(&config, &index))
    });
    if snapshot.is_err() {
        retain_registry(false);
    }
    snapshot.map(publish)
}

fn retain_registry(fenced: bool) {
    request_registry_reload();
    let live = REGISTRY.read_safe().clone();
    if let Some(live) = live {
        let index = featured::FeaturedIndex::load().ok();
        if let Some(registry) = live.retained(index.as_ref(), fenced) {
            publish(registry);
        }
    } else {
        // Startup must not load in-flight external files even without a previous snapshot.
        publish(PluginRegistry::load_builtins(
            &crate::session::Config::load_or_warn(),
        ));
    }
}

fn publish(registry: PluginRegistry) -> Arc<PluginRegistry> {
    let reg = Arc::new(registry);
    // The revision moves under the lock, for `hold_registry`.
    let mut slot = REGISTRY.write_safe();
    *slot = Some(reg.clone());
    agent_integration::install_pane_rules(&reg);
    bump_registry_revision();
    reg
}

/// Test-only fixed registry, restored on drop.
///
/// Holds the reload lock so a concurrent reload cannot swap the registry
/// between a test's setup and its assertions.
#[cfg(any(test, debug_assertions))]
pub struct TestRegistryGuard {
    previous: Option<Arc<PluginRegistry>>,
    _reload: std::sync::MutexGuard<'static, ()>,
}

#[cfg(any(test, debug_assertions))]
impl Drop for TestRegistryGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        let mut slot = REGISTRY.write_safe();
        *slot = previous.clone();
        match previous {
            Some(registry) => agent_integration::install_pane_rules(&registry),
            None => crate::tmux::detect::install_declared_pane_rules(Vec::new()),
        }
        bump_registry_revision();
    }
}

#[cfg(any(test, debug_assertions))]
pub fn install_test_registry(plugins: Vec<LoadedPlugin>) -> TestRegistryGuard {
    let reload = REGISTRY_RELOAD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let registry = Arc::new(PluginRegistry::from_test_plugins(plugins));
    let mut slot = REGISTRY.write_safe();
    let previous = slot.replace(registry.clone());
    agent_integration::install_pane_rules(&registry);
    bump_registry_revision();
    drop(slot);
    TestRegistryGuard {
        previous,
        _reload: reload,
    }
}

#[cfg(any(test, debug_assertions))]
pub struct ReloadRegistryOnDrop;

#[cfg(any(test, debug_assertions))]
impl Drop for ReloadRegistryOnDrop {
    fn drop(&mut self) {
        let _lock = crate::session::test_support::EnvGuard::unset(&[]);
        reload_registry();
    }
}

/// A `node` script that reports the pinned version, for `AOE_ACP_NODE`.
#[cfg(all(any(test, debug_assertions), unix))]
pub fn write_fake_node(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let node = dir.join(name);
    std::fs::write(
        &node,
        format!(
            "#!/bin/sh\necho {}\n",
            crate::acp::node::PINNED_NODE_VERSION
        ),
    )
    .unwrap();
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The first exec of a fresh script can outlast the Node probe's timeout on a loaded macOS runner.
    assert!(std::process::Command::new(&node)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap()
        .success());
    node
}

/// Installs a granted, enabled command-worker plugin into the current app dir. `command` is a
/// TOML array literal.
#[cfg(any(test, debug_assertions))]
pub fn install_test_plugin(
    plugin_id: &str,
    api_version: u32,
    capabilities: &[&str],
    command: &str,
) {
    use crate::session::{update_config, CapabilityGrant, PluginConfig};

    let caps = capabilities
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!(
        r#"
id = "{plugin_id}"
name = "Test"
version = "1.0.0"
api_version = {api_version}
capabilities = [{caps}]

[runtime]
kind = "command"
system = true
command = {command}
"#
    );
    let dir = plugins_dir().unwrap().join(plugin_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
    let parsed = aoe_plugin_api::PluginManifest::from_toml_str(&manifest).unwrap();
    let run_files = run_files::read(&dir, &parsed).unwrap();
    update_config(|config| {
        config.plugins.insert(
            plugin_id.to_string(),
            PluginConfig {
                grant: Some(CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes()),
                    capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
                    env_policy: None,
                    run_files: run_files.clone(),
                    takeover_policy: None,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..PluginConfig::default()
            },
        );
    })
    .unwrap();
}

#[cfg(test)]
mod node_env_tests {
    use super::node_env_for;
    use std::ffi::OsString;
    use std::path::Path;

    #[test]
    fn node_path_is_made_absolute() {
        let relative = super::absolute_node_path(Path::new("tools/node"), None).unwrap();
        assert!(relative.is_absolute() && relative.ends_with("tools/node"));
    }

    #[cfg(unix)]
    #[test]
    fn a_bare_node_name_resolves_through_the_given_search_path() {
        let temp = tempfile::tempdir().unwrap();
        let node = super::write_fake_node(temp.path(), "aoe-bare-node");
        let search = Some(temp.path().as_os_str().to_owned());
        assert_eq!(
            super::absolute_node_path(Path::new("aoe-bare-node"), search),
            Some(node)
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn node_env_resolves_aoe_acp_node() {
        let temp = tempfile::tempdir().unwrap();
        let node = super::write_fake_node(temp.path(), "node");
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", &node)]);

        let env = node_env_for(&super::resolve_node().unwrap().path);
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("AOE_NODE"), Some(node.into_os_string()));
        let path = get("PATH").expect("PATH");
        assert_eq!(std::env::split_paths(&path).next().unwrap(), temp.path());
    }

    #[test]
    fn node_env_sets_aoe_node_and_leads_path_with_its_dir() {
        let env = node_env_for(Path::new("/opt/aoe/node/bin/node"));
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            get("AOE_NODE"),
            Some(OsString::from("/opt/aoe/node/bin/node"))
        );
        let path = get("PATH").expect("PATH");
        let first = std::env::split_paths(&path).next().unwrap();
        assert_eq!(first, Path::new("/opt/aoe/node/bin"));
    }

    #[cfg(unix)]
    #[test]
    fn a_node_dir_that_cannot_join_path_yields_no_env() {
        assert!(node_env_for(Path::new("/opt/a:b/bin/node")).is_empty());
    }
}
