//! Plugin registry: the compiled-in first-party plugins, the externally

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use aoe_plugin_api::{PluginManifest, TrustLevel, UiSlot};

use super::featured::FeaturedIndex;
use super::integrity;
use super::page_folder::PageFolder;
use crate::session::{CapabilityGrant, Config};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationState {
    Builtin,
    Featured,
    Community,
    Local,
    Dev,
}

impl ValidationState {
    pub fn as_str(self) -> &'static str {
        match self {
            ValidationState::Builtin => "builtin",
            ValidationState::Featured => "featured",
            ValidationState::Community => "community",
            ValidationState::Local => "local",
            ValidationState::Dev => "dev",
        }
    }
}

pub struct BuiltinPlugin {
    pub manifest_toml: &'static str,
}

static WEB: BuiltinPlugin = BuiltinPlugin {
    manifest_toml: include_str!("../../plugins/aoe-web/aoe-plugin.toml"),
};
static WEB_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Adds `aoe.web`. The root crate calls it when it embeds the dashboard: a `web` feature
/// here would compile core a second time.
pub fn register_web() {
    WEB_REGISTERED.store(true, Ordering::Relaxed);
}

/// Registers `aoe.web` until dropped. Create it after a `ReloadRegistryOnDrop`,
/// which then reloads the registry without it.
#[cfg(test)]
pub(crate) struct WebRegistered;

#[cfg(test)]
impl WebRegistered {
    pub(crate) fn register() -> Self {
        register_web();
        Self
    }
}

#[cfg(test)]
impl Drop for WebRegistered {
    fn drop(&mut self) {
        WEB_REGISTERED.store(false, Ordering::Relaxed);
    }
}

pub fn builtins() -> &'static [BuiltinPlugin] {
    if WEB_REGISTERED.load(Ordering::Relaxed) {
        std::slice::from_ref(&WEB)
    } else {
        &[]
    }
}

pub fn is_builtin_id(id: &str) -> bool {
    builtins().iter().any(|b| {
        PluginManifest::from_toml_str(b.manifest_toml)
            .map(|m| m.id.as_str() == id)
            .unwrap_or(false)
    })
}

#[derive(Clone)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub enabled: bool,
    pub trust: TrustLevel,
    pub validation: ValidationState,
    pub source: Option<String>,
    pub dir: Option<PathBuf>,
    pub manifest_hash: String,
    pub granted: bool,
}

impl LoadedPlugin {
    pub fn id(&self) -> &str {
        self.manifest.id.as_str()
    }

    pub fn builtin(&self) -> bool {
        matches!(self.trust, TrustLevel::Builtin)
    }

    pub fn active(&self) -> bool {
        self.active_under(super::remote_exposure())
    }

    fn active_under(&self, remote: bool) -> bool {
        self.enabled && self.granted && !(remote && self.validation == ValidationState::Dev)
    }

    /// The revision of page `page_id` whose entry holds `bytes`.
    pub fn page_revision_of(&self, page_id: &str, bytes: &[u8]) -> String {
        let hash = PluginManifest::hash_bytes(bytes);
        // An update may change only the folder's files, but it has a new version.
        match self.manifest.page_files(page_id) {
            Some(_) => {
                PluginManifest::hash_bytes(format!("{hash} {}", self.manifest_hash).as_bytes())
            }
            None => hash,
        }
    }

    /// Whether page `page_id` may load `https:` images: only when it asks, in a pinned release,
    /// since an image's address can carry data out and a release reviewed without it must not get it.
    pub fn loads_web_images(&self, page_id: &str) -> bool {
        // The pin skips `.git` and the build output, so a page loaded from there was not reviewed.
        let pinned = |path: Option<&str>| {
            path.is_none_or(|path| {
                let mut parts = path.split('/').filter(|part| *part != ".");
                parts
                    .next()
                    .is_some_and(|first| !first.eq_ignore_ascii_case(integrity::BUILD_OUTPUT_DIR))
                    && path
                        .split('/')
                        .all(|part| !part.eq_ignore_ascii_case(".git"))
            })
        };
        self.validation == ValidationState::Featured
            && self.manifest.page_web_images(page_id)
            && self
                .manifest
                .page_entry(page_id)
                .is_some_and(|e| pinned(Some(e)))
            && pinned(self.manifest.page_files(page_id))
    }

    /// An enabled, approved dev plugin that `aoe serve --remote` keeps inactive.
    pub fn held_by_remote(&self) -> bool {
        self.active_under(false) && !self.active()
    }

    pub fn needs_reapproval(&self) -> bool {
        !self.builtin() && !self.granted
    }
}

fn grant_covers_files(grant: &CapabilityGrant, manifest: &PluginManifest, dir: &Path) -> bool {
    match super::run_files::read(dir, manifest) {
        Ok(files) => files == grant.run_files,
        Err(error) => {
            tracing::warn!(target: "plugin", plugin = %manifest.id.as_str(), "cannot check the files it runs: {error:#}");
            false
        }
    }
}

fn grant_covers_adapters(grant: &CapabilityGrant, manifest: &PluginManifest, dir: &Path) -> bool {
    super::agent_integration::adapter_digests(dir, &manifest.agent_integrations)
        == grant.adapter_digests
}

fn grant_covers_manifest(
    grant: &CapabilityGrant,
    manifest: &PluginManifest,
    manifest_hash: &str,
) -> bool {
    grant.manifest_hash == manifest_hash
        && grant.env_policy
            == super::agent_integration::inherited_env_policy(
                manifest.id.as_str(),
                &manifest.agent_integrations,
            )
        && manifest
            .capabilities
            .iter()
            .all(|c| grant.capabilities.iter().any(|g| g == c.as_str()))
}

fn grant_covers_takeover(grant: &CapabilityGrant, manifest: &PluginManifest) -> bool {
    super::agent_integration::TakeoverPolicy::for_manifest(manifest)
        .covered_by(grant.takeover_policy.as_deref())
}

pub(super) fn grant_covers(
    grant: &CapabilityGrant,
    manifest: &PluginManifest,
    manifest_hash: &str,
    plugin_dir: &Path,
) -> bool {
    grant_covers_manifest(grant, manifest, manifest_hash)
        && grant_covers_takeover(grant, manifest)
        && grant_covers_files(grant, manifest, plugin_dir)
        && grant_covers_adapters(grant, manifest, plugin_dir)
}

/// A previously approved sandbox filter that does not run.
#[derive(Clone)]
struct PausedRewrite {
    id: String,
    validation: ValidationState,
    /// It lost its pin or was withdrawn, so approving it again does not load it.
    skipped: bool,
}

type FolderListing = std::sync::OnceLock<Option<Arc<PageFolder>>>;

pub struct PluginRegistry {
    plugins: Vec<LoadedPlugin>,
    /// Approved plugins that are inactive only because a file they run changed. A featured one
    /// may be here alone: the edit also cost it the pin its reserved name needs.
    edited: Vec<LoadedPlugin>,
    /// Installed plugins left out of `plugins` because their version was withdrawn.
    withdrawn: Vec<LoadedPlugin>,
    withdrawal_notices: Vec<String>,
    load_errors: Vec<String>,
    paused_sandbox_rewrites: Vec<PausedRewrite>,
    // A replacement may use the same path and manifest but has a different tree identity.
    tree_identities: HashMap<String, (u64, u64)>,
    /// The hash of each page's file, by page URL.
    page_revisions: HashMap<String, String>,
    /// Listed when first asked for, by plugin and folder; `None` when it could not be.
    page_folders: std::sync::Mutex<HashMap<(String, String), Arc<FolderListing>>>,
    /// A granted plugin's approved adapter digests, by plugin id then ACP agent id.
    adapter_grants: HashMap<String, BTreeMap<String, String>>,
}

fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

fn tree_identities(plugins: &[LoadedPlugin]) -> HashMap<String, (u64, u64)> {
    plugins
        .iter()
        .filter_map(|p| Some((p.id().to_owned(), directory_identity(p.dir.as_deref()?)?)))
        .collect()
}

fn page_revisions(plugins: &[LoadedPlugin]) -> HashMap<String, String> {
    let pages = plugins.iter().flat_map(|p| {
        let pages = p.manifest.ui.iter().filter(|u| u.slot == UiSlot::Page);
        pages.map(move |u| (p, u))
    });
    pages
        .filter_map(|(p, u)| {
            let path = super::contributions::resolve_under_dir(p, u.entry.as_deref()?)?;
            let revision = p.page_revision_of(&u.id, &std::fs::read(path).ok()?);
            Some((super::view::page_url(p.id(), &u.id), revision))
        })
        .collect()
}

impl PluginRegistry {
    #[cfg(any(test, debug_assertions))]
    pub fn from_test_plugins(plugins: Vec<LoadedPlugin>) -> Self {
        Self {
            tree_identities: tree_identities(&plugins),
            plugins,
            edited: Vec::new(),
            withdrawn: Vec::new(),
            withdrawal_notices: Vec::new(),
            load_errors: Vec::new(),
            paused_sandbox_rewrites: Vec::new(),
            page_revisions: HashMap::new(),
            page_folders: Default::default(),
            adapter_grants: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub fn with_adapter_grant(
        mut self,
        plugin_id: &str,
        digests: BTreeMap<String, String>,
    ) -> Self {
        self.adapter_grants.insert(plugin_id.to_string(), digests);
        self
    }

    pub(super) fn load_builtins(config: &Config) -> Self {
        let mut plugins = Vec::new();
        let mut load_errors = Vec::new();

        for builtin in builtins() {
            match PluginManifest::from_toml_str(builtin.manifest_toml) {
                Ok(manifest) => {
                    let enabled = config
                        .plugins
                        .get(manifest.id.as_str())
                        .map(|p| p.enabled)
                        .unwrap_or(true);
                    let manifest_hash =
                        PluginManifest::hash_bytes(builtin.manifest_toml.as_bytes());
                    plugins.push(LoadedPlugin {
                        manifest,
                        enabled,
                        trust: TrustLevel::Builtin,
                        validation: ValidationState::Builtin,
                        source: None,
                        dir: None,
                        manifest_hash,
                        granted: true,
                    });
                }
                Err(e) => {
                    load_errors.push(format!("builtin manifest invalid: {e}"));
                }
            }
        }

        Self {
            plugins,
            load_errors,
            tree_identities: HashMap::new(),
            edited: Vec::new(),
            withdrawn: Vec::new(),
            withdrawal_notices: Vec::new(),
            paused_sandbox_rewrites: Vec::new(),
            page_revisions: HashMap::new(),
            page_folders: Default::default(),
            adapter_grants: HashMap::new(),
        }
    }

    pub fn load(config: &Config) -> Self {
        let index = FeaturedIndex::load();
        let mut registry =
            Self::load_with_index(config, index.as_ref().unwrap_or(&FeaturedIndex::default()));
        if let Err(error) = index {
            registry
                .load_errors
                .push(format!("reading featured plugin index: {error:#}"));
        }
        registry
    }

    pub(super) fn load_with_index(config: &Config, featured: &FeaturedIndex) -> Self {
        let Self {
            mut plugins,
            mut load_errors,
            mut paused_sandbox_rewrites,
            ..
        } = Self::load_builtins(config);
        let unpinned = load_external(
            config,
            featured,
            &mut plugins,
            &mut load_errors,
            &mut paused_sandbox_rewrites,
        );
        let adapter_grants = plugins
            .iter()
            .filter(|p| p.granted && p.dir.is_some())
            .filter_map(|p| {
                let grant = config.plugins.get(p.id())?.grant.as_ref()?;
                Some((p.id().to_string(), grant.adapter_digests.clone()))
            })
            .collect();

        let edited = plugins
            .iter()
            .chain(&unpinned)
            .filter(|p| p.needs_reapproval())
            .filter(|p| {
                let grant = config.plugins.get(p.id()).and_then(|c| c.grant.as_ref());
                p.dir.is_some()
                    && grant.is_some_and(|g| {
                        grant_covers_manifest(g, &p.manifest, &p.manifest_hash)
                            && grant_covers_takeover(g, &p.manifest)
                    })
            })
            .cloned()
            .collect();
        let mut withdrawn: Vec<_> = unpinned
            .into_iter()
            .filter(|p| p.source.is_some() && featured.is_revoked(p.id(), &p.manifest.version))
            .filter(|p| !plugins.iter().any(|loaded| loaded.id() == p.id()))
            .collect();
        // A stale copy sorts after the installed one.
        withdrawn.dedup_by(|b, a| a.id() == b.id());
        let withdrawal_notices = withdrawal_notices(featured, &withdrawn);
        let mut registry = Self {
            edited,
            withdrawn,
            withdrawal_notices,
            tree_identities: tree_identities(&plugins),
            page_revisions: page_revisions(&plugins),
            page_folders: Default::default(),
            adapter_grants,
            plugins,
            load_errors,
            paused_sandbox_rewrites,
        };
        // With web images, list the scripts now, with the release the pin checked, not when first opened.
        for plugin in registry.active() {
            let pages = plugin.manifest.ui.iter().filter(|u| u.slot == UiSlot::Page);
            for (page, folder) in pages.filter_map(|u| Some((&u.id, u.files.as_deref()?))) {
                if plugin.loads_web_images(page) {
                    registry.page_folder(plugin, folder);
                }
            }
        }
        // An update may replace the tree between the pin check and these reads; then the pin vouched for neither.
        let replaced: Vec<String> = registry
            .active()
            .filter(|p| p.validation == ValidationState::Featured)
            .filter(|p| p.manifest.ui.iter().any(|u| p.loads_web_images(&u.id)))
            .filter(|p| {
                let hash = p.dir.as_deref().map(integrity::tree_hash);
                !featured
                    .get(p.id())
                    .is_some_and(|entry| hash.is_some_and(|h| h.is_ok_and(|h| entry.verifies(&h))))
            })
            .map(|p| p.id().to_string())
            .collect();
        for id in replaced {
            let pages = super::view::page_url(&id, "");
            registry
                .page_revisions
                .retain(|url, _| !url.starts_with(&pages));
            registry
                .page_folders
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(plugin, _), _| plugin != &id);
        }
        registry
    }

    /// Applies withdrawals and recovery fencing without consulting mutable plugin trees.
    pub(super) fn retained(&self, featured: Option<&FeaturedIndex>, fenced: bool) -> Option<Self> {
        let revoked = |p: &LoadedPlugin| {
            p.validation != ValidationState::Dev
                && featured.is_some_and(|index| index.is_revoked(p.id(), &p.manifest.version))
        };
        let blocked = |p: &LoadedPlugin| fenced && !p.builtin() && p.granted;
        if !self.plugins.iter().any(|p| revoked(p) || blocked(p))
            && !self.edited.iter().any(|p| fenced || revoked(p))
        {
            return None;
        }
        let mut paused_sandbox_rewrites = self.paused_sandbox_rewrites.clone();
        let mut plugins = Vec::with_capacity(self.plugins.len());
        let mut withdrawn = self.withdrawn.clone();
        for p in &self.plugins {
            let gone = revoked(p);
            let blocked = blocked(p);
            if (gone || blocked)
                && p.enabled
                && p.granted
                && super::mcp_rewrite::declares_rewrite(&p.manifest)
            {
                paused_sandbox_rewrites.push(PausedRewrite {
                    id: p.id().to_string(),
                    validation: p.validation,
                    skipped: true,
                });
            }
            if gone {
                withdrawn.push(p.clone());
            } else {
                let mut p = p.clone();
                p.granted &= !blocked;
                plugins.push(p);
            }
        }
        // The listed page folders stay: they were read with the release the pin checked.
        let page_folders = self
            .page_folders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let adapter_grants = plugins
            .iter()
            .filter(|p| p.granted)
            .filter_map(|p| Some((p.id().to_owned(), self.adapter_grants.get(p.id())?.clone())))
            .collect();
        Some(Self {
            plugins,
            edited: self
                .edited
                .iter()
                .filter(|p| !fenced && !revoked(p))
                .cloned()
                .collect(),
            withdrawal_notices: featured.map_or_else(
                || self.withdrawal_notices.clone(),
                |index| withdrawal_notices(index, &withdrawn),
            ),
            withdrawn,
            load_errors: self.load_errors.clone(),
            paused_sandbox_rewrites,
            tree_identities: self.tree_identities.clone(),
            page_revisions: self.page_revisions.clone(),
            page_folders: page_folders.into(),
            adapter_grants,
        })
    }

    pub(super) fn same_installed_tree(&self, plugin: &LoadedPlugin) -> bool {
        plugin
            .dir
            .as_deref()
            .and_then(directory_identity)
            .is_some_and(|id| self.tree_identities.get(plugin.id()) == Some(&id))
    }

    /// A page must not use a committed grant to open files from an in-flight replacement.
    pub fn hold_page_tree(&self, plugin_id: &str) -> Option<std::fs::File> {
        let plugin = self.get(plugin_id).filter(|p| p.active())?;
        let tree = super::install::try_hold_installed_tree(plugin.id()).ok()??;
        self.same_installed_tree(plugin).then_some(tree)
    }

    pub fn all(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    pub fn withdrawn(&self) -> &[LoadedPlugin] {
        &self.withdrawn
    }

    /// Enabled, approved plugins that only an edited file they run keeps inactive.
    pub fn edited(&self) -> impl Iterator<Item = &LoadedPlugin> {
        let held = super::remote_exposure();
        self.edited
            .iter()
            .filter(move |p| p.enabled && !(held && p.validation == ValidationState::Dev))
    }

    pub fn active(&self) -> impl Iterator<Item = &LoadedPlugin> {
        self.plugins.iter().filter(|p| p.active())
    }

    pub fn get(&self, plugin_id: &str) -> Option<&LoadedPlugin> {
        self.plugins.iter().find(|p| p.id() == plugin_id)
    }

    /// The first paused sandbox filter, and what resumes the session's servers.
    pub(super) fn paused_sandbox_rewriter(&self) -> Option<(&str, &'static str)> {
        let remote = super::remote_exposure();
        self.paused_sandbox_rewrites
            .iter()
            .filter(|p| !remote || p.validation != ValidationState::Dev)
            // A leftover copy of an active plugin pauses nothing.
            .find(|p| !self.get(&p.id).is_some_and(LoadedPlugin::active))
            .map(|p| {
                let fix = if p.skipped {
                    "sandbox MCP filtering is paused until the plugin is updated or uninstalled"
                } else {
                    "sandbox MCP filtering is paused until the plugin is updated or approved again"
                };
                (p.id.as_str(), fix)
            })
    }

    /// The adapter lock digest the user approved for `acp_id`, fixed when the registry loaded.
    pub fn granted_adapter_digest(&self, plugin_id: &str, acp_id: &str) -> Option<&str> {
        self.adapter_grants
            .get(plugin_id)?
            .get(acp_id)
            .map(String::as_str)
    }

    /// One text per [`Self::withdrawn`] plugin, for the terminal and the log. The dashboard
    /// and the TUI mark the plugin's row instead.
    pub fn withdrawal_notices(&self) -> &[String] {
        &self.withdrawal_notices
    }

    pub fn load_errors(&self) -> &[String] {
        &self.load_errors
    }

    /// Changes when an update replaces the page's file; `None` when it could not be read.
    pub fn page_revision(&self, page_url: &str) -> Option<&str> {
        self.page_revisions.get(page_url).map(String::as_str)
    }

    /// Drops the plugin's listed page folders, so the next request lists them again.
    pub fn forget_page_folders(&self, plugin_id: &str) {
        self.page_folders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|(id, _), _| id != plugin_id);
    }

    /// The files a page's document may load. Reads the folder the first time, so call it where blocking is fine.
    pub fn page_folder(&self, plugin: &LoadedPlugin, folder: &str) -> Option<Arc<PageFolder>> {
        let listing = self
            .page_folders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry((plugin.id().to_string(), folder.to_string()))
            .or_default()
            .clone();
        // Outside the lock that every page and file request takes; callers for this folder share one walk.
        listing
            .get_or_init(|| {
                PageFolder::list(plugin.id(), plugin.dir.as_ref()?, folder)
                    .inspect_err(|error| {
                        tracing::warn!(target: "plugin.page", plugin = plugin.id(), folder, "page files are not served: {error:#}");
                    })
                    .ok()
                    .map(Arc::new)
            })
            .clone()
    }
}

fn withdrawal_notices(featured: &FeaturedIndex, withdrawn: &[LoadedPlugin]) -> Vec<String> {
    withdrawn
        .iter()
        .filter_map(|p| {
            let (name, version) = (&p.manifest.name, &p.manifest.version);
            featured.withdrawal_notice(p.id(), name, version, p.source.as_deref())
        })
        .collect()
}

/// Whether the loader loads the external plugin directory `dir` as `id`, and whether the
/// configured grant covers its installed manifest.
pub(crate) struct InstalledPluginState {
    pub granted: bool,
}

pub(crate) fn installed_plugin_state(
    config: &Config,
    id: &str,
    dir: &Path,
) -> Option<InstalledPluginState> {
    let entry = config.plugins.get(id)?;
    let bytes = std::fs::read(dir.join("aoe-plugin.toml")).ok()?;
    let manifest = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| PluginManifest::from_toml_str(text).ok())?;
    if manifest.id.as_str() != id || is_builtin_id(id) {
        return None;
    }
    if manifest.host_compat(env!("CARGO_PKG_VERSION")).is_err() {
        return None;
    }
    let featured = FeaturedIndex::load().unwrap_or_default();
    let validation = validation_for(&featured, id, dir, entry.source.as_deref(), entry.dev);
    let dev = matches!(validation, ValidationState::Dev);
    if !dev
        && (featured.is_revoked(id, &manifest.version)
            || manifest.id.is_reserved_namespace() && validation != ValidationState::Featured)
    {
        return None;
    }
    let manifest_hash = PluginManifest::hash_bytes(&bytes);
    let granted = entry
        .grant
        .as_ref()
        .is_some_and(|grant| grant_covers(grant, &manifest, &manifest_hash, dir));
    Some(InstalledPluginState { granted })
}

/// `Featured` is re-derived from the featured index and tree hash, never trusted from the
/// user-writable lockfile, because it also lifts the reserved-namespace gate. `Dev` needs a
/// local source and outranks `Featured`, so a dev install never reads as verified.
fn validation_for(
    featured: &FeaturedIndex,
    id: &str,
    dir: &Path,
    source: Option<&str>,
    dev: bool,
) -> ValidationState {
    if dev && source.is_some_and(|s| !s.starts_with("gh:")) {
        return ValidationState::Dev;
    }
    if let Some(entry) = featured.get(id) {
        if integrity::tree_hash(dir).is_ok_and(|h| entry.verifies(&h)) {
            return ValidationState::Featured;
        }
    }
    match source {
        Some(s) if s.starts_with("gh:") => ValidationState::Community,
        _ => ValidationState::Local,
    }
}

/// Returns the plugins it skipped because their reserved name has no matching pin.
fn load_external(
    config: &Config,
    featured: &FeaturedIndex,
    plugins: &mut Vec<LoadedPlugin>,
    load_errors: &mut Vec<String>,
    paused_sandbox_rewrites: &mut Vec<PausedRewrite>,
) -> Vec<LoadedPlugin> {
    let unpinned = Vec::new();
    let root = match super::plugins_dir() {
        Ok(root) => root,
        Err(e) => {
            load_errors.push(format!("cannot resolve plugins dir: {e}"));
            return unpinned;
        }
    };
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return unpinned,
        Err(e) => {
            load_errors.push(format!("reading {}: {e}", root.display()));
            return unpinned;
        }
    };

    let mut dirs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                load_errors.push(format!("reading an entry in {}: {e}", root.display()));
                continue;
            }
        };
        let dir = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !dir.is_dir() {
            continue;
        }
        dirs.push(dir);
    }
    load_external_dirs(
        config,
        featured,
        plugins,
        load_errors,
        paused_sandbox_rewrites,
        dirs,
    )
}

/// Loads external plugins from `dirs`, parsing and validating every candidate first and then
/// sorting by plugin id so registration order does not depend on filesystem iteration order.
fn load_external_dirs(
    config: &Config,
    featured: &FeaturedIndex,
    plugins: &mut Vec<LoadedPlugin>,
    load_errors: &mut Vec<String>,
    paused_sandbox_rewrites: &mut Vec<PausedRewrite>,
    dirs: impl IntoIterator<Item = PathBuf>,
) -> Vec<LoadedPlugin> {
    let mut unpinned = Vec::new();

    struct Pending {
        id: String,
        dir: PathBuf,
        manifest: PluginManifest,
        source: Option<String>,
        validation: ValidationState,
        skipped: bool,
        manifest_hash: String,
        enabled: bool,
        prior_grant: Option<CapabilityGrant>,
    }

    let mut pending: Vec<Pending> = Vec::new();

    for dir in dirs {
        let manifest_path = dir.join("aoe-plugin.toml");
        let bytes = match std::fs::read(&manifest_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                load_errors.push(format!("reading {}: {e}", manifest_path.display()));
                continue;
            }
        };
        let manifest = match std::str::from_utf8(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|t| PluginManifest::from_toml_str(t).map_err(|e| e.to_string()))
        {
            Ok(manifest) => manifest,
            Err(e) => {
                load_errors.push(format!("plugin at {}: {e}", dir.display()));
                continue;
            }
        };
        let id = manifest.id.as_str().to_string();

        // Non-fatal at load: an aoe upgrade must not brick startup.
        if let Err(msg) = manifest.host_compat(env!("CARGO_PKG_VERSION")) {
            load_errors.push(format!("plugin {id:?} at {}: {msg}", dir.display()));
            continue;
        }

        let plugin_config = config.plugins.get(&id);
        let source = plugin_config.and_then(|p| p.source.clone());
        let dev = plugin_config.is_some_and(|p| p.dev);
        let validation = validation_for(featured, &id, &dir, source.as_deref(), dev);

        let withdrawn = !matches!(validation, ValidationState::Dev)
            && featured.is_revoked(&id, &manifest.version);
        let skipped = withdrawn
            || manifest.id.is_reserved_namespace()
                && !matches!(validation, ValidationState::Featured | ValidationState::Dev);
        // An installed withdrawn plugin has its own row and notice.
        if skipped && !(withdrawn && source.is_some()) {
            load_errors.push(if withdrawn {
                format!(
                    "plugin {id:?} at {} was withdrawn and was skipped",
                    dir.display()
                )
            } else {
                format!(
                    "plugin {id:?} at {} uses a reserved namespace and was skipped",
                    dir.display()
                )
            });
        }

        let manifest_hash = PluginManifest::hash_bytes(&bytes);
        let enabled = plugin_config.map(|p| p.enabled).unwrap_or(true);
        let prior_grant = plugin_config
            .and_then(|p| p.grant.as_ref())
            .filter(|g| grant_covers_manifest(g, &manifest, &manifest_hash))
            .cloned();

        pending.push(Pending {
            id,
            dir,
            manifest,
            source,
            validation,
            skipped,
            manifest_hash,
            enabled,
            prior_grant,
        });
    }

    // Deterministic order by plugin id, independent of filesystem order. Equal ids prefer the
    // canonical install tree (plugins/<id>, whose leaf equals the plugin id), so a stale copy
    // never outranks the copy the plugin manager updated in place.
    pending.sort_by(|a, b| {
        a.id.cmp(&b.id).then_with(|| {
            let canonical =
                |p: &Pending| p.dir.file_name().and_then(|n| n.to_str()) == Some(p.id.as_str());
            // Canonical first; fall back to directory order.
            canonical(b)
                .cmp(&canonical(a))
                .then_with(|| a.dir.cmp(&b.dir))
        })
    });

    for candidate in pending {
        let id = candidate.id.clone();
        if !candidate.skipped && (is_builtin_id(&id) || plugins.iter().any(|p| p.id() == id)) {
            load_errors.push(format!(
                "plugin {id:?} at {} collides with an existing plugin id and was skipped",
                candidate.dir.display()
            ));
            continue;
        }

        let prior_grant = candidate.prior_grant;
        let granted = prior_grant.as_ref().is_some_and(|g| {
            grant_covers_takeover(g, &candidate.manifest)
                && grant_covers_files(g, &candidate.manifest, &candidate.dir)
                && grant_covers_adapters(g, &candidate.manifest, &candidate.dir)
        });
        if candidate.enabled
            && prior_grant.is_some()
            && (!granted || candidate.skipped)
            && super::mcp_rewrite::declares_rewrite(&candidate.manifest)
        {
            paused_sandbox_rewrites.push(PausedRewrite {
                id: id.clone(),
                validation: candidate.validation,
                skipped: candidate.skipped,
            });
        }

        let list = if candidate.skipped {
            &mut unpinned
        } else {
            &mut *plugins
        };
        list.push(LoadedPlugin {
            manifest: candidate.manifest,
            enabled: candidate.enabled,
            trust: TrustLevel::Community,
            validation: candidate.validation,
            source: candidate.source,
            dir: Some(candidate.dir),
            manifest_hash: candidate.manifest_hash,
            granted,
        });
    }
    unpinned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_plugins_are_inactive_only_under_remote_exposure() {
        let manifest = PluginManifest::from_toml_str(
            "id = \"acme.dev\"\nname = \"Dev\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        for (validation, remote, active) in [
            (ValidationState::Dev, false, true),
            (ValidationState::Dev, true, false),
            (ValidationState::Community, true, true),
        ] {
            let plugin = LoadedPlugin {
                manifest: manifest.clone(),
                enabled: true,
                trust: TrustLevel::Community,
                validation,
                source: None,
                dir: None,
                manifest_hash: "sha256:0".to_string(),
                granted: true,
            };
            assert_eq!(
                plugin.active_under(remote),
                active,
                "{validation:?} {remote}"
            );
        }
    }

    #[test]
    fn web_images_need_a_featured_page_that_asks_from_pinned_files() {
        let plugin = |validation, keys: &str| LoadedPlugin {
            manifest: PluginManifest::from_toml_str(&format!(
                "id = \"acme.board\"\nname = \"Board\"\nversion = \"1.0.0\"\napi_version = 64\n\n\
                 [[ui]]\nslot = \"page\"\nid = \"board\"\ntitle = \"Board\"\n{keys}"
            ))
            .unwrap(),
            enabled: true,
            trust: TrustLevel::Community,
            validation,
            source: None,
            dir: None,
            manifest_hash: "sha256:0".to_string(),
            granted: true,
        };
        let asks = "web_images = true\nentry = \"dist/board.html\"\n";
        for (validation, keys, loads) in [
            (ValidationState::Featured, asks.to_string(), true),
            (ValidationState::Community, asks.to_string(), false),
            (
                ValidationState::Featured,
                "entry = \"dist/board.html\"\n".to_string(),
                false,
            ),
            (
                ValidationState::Featured,
                asks.replace("dist/", "./.aoe-build/"),
                false,
            ),
            (
                ValidationState::Featured,
                format!("{asks}files = \".aoe-build/parts\"\n"),
                false,
            ),
            (
                ValidationState::Featured,
                asks.replace("dist/", "dist/.Git/"),
                false,
            ),
            (
                ValidationState::Featured,
                asks.replace("dist/", ".AOE-BUILD/"),
                false,
            ),
        ] {
            assert_eq!(
                plugin(validation, &keys).loads_web_images("board"),
                loads,
                "{validation:?} {keys}"
            );
        }
    }

    #[test]
    fn grant_covers_requires_matching_hash_and_caps() {
        let manifest = PluginManifest::from_toml_str(
            r#"
id = "acme.thing"
name = "Thing"
version = "1.0.0"
api_version = 2
capabilities = ["net", "fs.read"]
"#,
        )
        .unwrap();
        let hash = "sha256:abc";

        let full = CapabilityGrant {
            manifest_hash: hash.to_string(),
            capabilities: vec!["net".into(), "fs.read".into()],
            env_policy: None,
            run_files: Default::default(),
            takeover_policy: None,
            adapter_digests: Default::default(),
            granted_at: crate::time::Timestamp::now(),
        };
        assert!(grant_covers(&full, &manifest, hash, Path::new(".")));

        let stale = CapabilityGrant {
            manifest_hash: "sha256:old".to_string(),
            env_policy: None,
            ..full.clone()
        };
        assert!(!grant_covers(&stale, &manifest, hash, Path::new(".")));

        let partial = CapabilityGrant {
            manifest_hash: hash.to_string(),
            capabilities: vec!["net".into()],
            env_policy: None,
            run_files: Default::default(),
            takeover_policy: None,
            adapter_digests: Default::default(),
            granted_at: crate::time::Timestamp::now(),
        };
        assert!(!grant_covers(&partial, &manifest, hash, Path::new(".")));
    }

    #[test]
    fn grant_stops_covering_when_adapter_lock_changes() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = dir.path().join("adapter");
        std::fs::create_dir(&adapter).unwrap();
        std::fs::write(adapter.join("package.json"), b"{}").unwrap();
        std::fs::write(adapter.join("package-lock.json"), b"v1").unwrap();
        let manifest = PluginManifest::from_toml_str(
            r#"
id = "acme.thing"
name = "Thing"
version = "1.0.0"
api_version = 63
capabilities = ["acp.agent.provide"]
[[agent_integrations]]
tool = "example"
command = "example"
[agent_integrations.acp]
id = "example"
display_name = "Example"
failure_policy = "neutral_boot"
[agent_integrations.acp.proxy]
command = "bin/proxy"
protocol_version = 2
primitive_schema_version = 3
[agent_integrations.acp.adapter]
upstream_package = "@example/acp"
upstream_pin = "1.2.3"
package_dir = "adapter"
"#,
        )
        .unwrap();
        let digests = || {
            super::super::agent_integration::adapter_digests(
                dir.path(),
                &manifest.agent_integrations,
            )
        };
        let grant = CapabilityGrant {
            manifest_hash: "sha256:abc".to_string(),
            capabilities: vec!["acp.agent.provide".into()],
            env_policy: None,
            run_files: Default::default(),
            takeover_policy: super::super::agent_integration::fixture_takeover_policy(&manifest),
            adapter_digests: digests(),
            granted_at: crate::time::Timestamp::now(),
        };
        assert!(grant_covers(&grant, &manifest, "sha256:abc", dir.path()));
        // A grant from before adapters were approved: the load counts it as edited, not never approved.
        let upgraded = CapabilityGrant {
            adapter_digests: Default::default(),
            ..grant.clone()
        };
        std::fs::write(adapter.join("package-lock.json"), b"v2").unwrap();
        for stale in [&grant, &upgraded] {
            assert!(!grant_covers(stale, &manifest, "sha256:abc", dir.path()));
            assert!(grant_covers_manifest(stale, &manifest, "sha256:abc"));
        }

        // An unreadable lock drops only that adapter, so the plugin stays approvable.
        std::fs::remove_file(adapter.join("package-lock.json")).unwrap();
        let reapproved = CapabilityGrant {
            adapter_digests: digests(),
            ..grant
        };
        assert!(reapproved.adapter_digests.is_empty());
        assert!(grant_covers(
            &reapproved,
            &manifest,
            "sha256:abc",
            dir.path()
        ));
    }

    #[test]
    #[serial_test::serial]
    fn external_plugins_load_in_id_order_regardless_of_dir_order() {
        use crate::session::Config;

        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();

        let plugins = crate::plugin::plugins_dir().unwrap();
        // Directory names sort opposite to the ids, and the test hands the directories in
        // reverse id order, so only sorting by id passes.
        for (dir_name, id) in [
            ("aaa-zeta-dir", "zeta.plugin"),
            ("zzz-alpha-dir", "alpha.plugin"),
        ] {
            let d = plugins.join(dir_name);
            std::fs::create_dir_all(&d).unwrap();
            let manifest_str = format!(
                "id = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\napi_version = 64\n\
                 [[ui]]\nslot = \"page\"\nid = \"page\"\ntitle = \"{id} page\"\nentry = \"index.html\"\n"
            );
            std::fs::write(d.join("aoe-plugin.toml"), &manifest_str).unwrap();
        }

        let config = Config::default();
        let mut loaded = Vec::new();
        let mut load_errors = Vec::new();
        let mut paused = Vec::new();
        let featured = FeaturedIndex::default();
        load_external_dirs(
            &config,
            &featured,
            &mut loaded,
            &mut load_errors,
            &mut paused,
            [plugins.join("aaa-zeta-dir"), plugins.join("zzz-alpha-dir")],
        );
        assert!(load_errors.is_empty(), "{load_errors:?}");
        let ids: Vec<&str> = loaded.iter().map(|p| p.id()).collect();
        assert_eq!(ids, vec!["alpha.plugin", "zeta.plugin"]);
    }

    #[test]
    #[serial_test::serial]
    fn external_duplicate_ids_prefer_canonical_dir() {
        use crate::session::Config;

        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();

        let plugins = crate::plugin::plugins_dir().unwrap();
        let id = "dup.plugin";
        // canonical leaf == id; stale leaf sorts before it lexicographically.
        let canonical = plugins.join(id);
        let stale = plugins.join("aaa-stale");
        let manifest_str =
            format!("id = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\napi_version = 64\n");
        for d in [&canonical, &stale] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("aoe-plugin.toml"), &manifest_str).unwrap();
        }

        for dirs in [
            [canonical.clone(), stale.clone()],
            [stale.clone(), canonical.clone()],
        ] {
            let config = Config::default();
            let mut loaded = Vec::new();
            let mut load_errors = Vec::new();
            let mut paused = Vec::new();
            let featured = FeaturedIndex::default();
            load_external_dirs(
                &config,
                &featured,
                &mut loaded,
                &mut load_errors,
                &mut paused,
                dirs,
            );
            assert_eq!(loaded.len(), 1, "{load_errors:?}");
            assert_eq!(loaded[0].id(), id);
            assert_eq!(loaded[0].dir.as_ref(), Some(&canonical));
            assert!(
                load_errors
                    .iter()
                    .any(|e| e.contains("aaa-stale") && e.contains("collides")),
                "{load_errors:?}"
            );
        }
    }
}
