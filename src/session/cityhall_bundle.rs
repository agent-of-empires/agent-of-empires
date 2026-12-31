//! The CityHall config bundle: one document describing how a CityHall-hosted aoe workspace should
//! be set up.

use anyhow::{anyhow, bail, Context, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use super::config::settings_schema::{
    apply_changed_leaves, merge_json, schema, strip_local_only, validate_patch, Scope,
};
use super::config::{update_config, Config, PluginConfig};
use super::get_app_dir;
use super::mcp::mcp_overrides::reconcile_cityhall_servers;
use super::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};
use super::projects::{self, Project, ProjectScope};

/// Oldest format version. [`export`] writes it for a plugin-free bundle, so any aoe can read
/// an export.
const BASE_SCHEMA_VERSION: u32 = 1;

/// Format version of a bundle with `[[mcp_servers]]`. An older aoe refuses it outright
/// instead of silently dropping the section.
const MCP_SCHEMA_VERSION: u32 = 2;

/// Format version of a bundle with `[[plugins]]`. An older aoe refuses it outright
/// instead of silently ignoring the section.
const PLUGINS_SCHEMA_VERSION: u32 = 3;

/// Subdirectory of the app dir bundle repos are cloned into.
const REPOS_DIR: &str = "repos";

/// Credential store the `[git]` section writes, read by
/// `credential.helper store --file=...`.
const CREDENTIALS_FILE: &str = "git-credentials";

/// Where the `[git]` section's SSH key and its host keys go, read by the `core.sshCommand` it
/// configures.
const SSH_DIR: &str = "ssh";
const SSH_KEY_FILE: &str = "id_cityhall";
const SSH_KNOWN_HOSTS_FILE: &str = "known_hosts";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CityHallBundle {
    pub schema_version: u32,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,

    /// Sparse aoe settings overrides: section -> field -> value.
    #[serde(default = "empty_object", skip_serializing_if = "is_empty_object")]
    pub settings: Value,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<BundleProject>,

    /// Git identity and credential. Spliced in by CityHall per user; never
    /// written by [`export`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitIdentity>,

    /// Global MCP servers (HTTP), written to `mcp.json`. Needs `schema_version = 2`. A v1 bundle
    /// leaves managed servers alone and an empty v2 list removes them. A v3 bundle reconciles only
    /// when the section is present. Never written by [`export`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<BundleMcpServer>>,

    /// Plugin sources to install in the workspace. Needs `schema_version = 3`. A plugin the
    /// bundle does not name is left alone: the section installs, it never uninstalls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<BundlePlugin>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    /// Which aoe wrote the document. Informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_by: Option<String>,
}

/// A repo a workspace should have, addressed by remote so it is reproducible on
/// a machine that has never seen the admin's filesystem.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BundleProject {
    /// Registry name, and the directory name under `<app_dir>/repos`.
    pub name: String,
    pub remote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_base_branch: Option<String>,
}

/// An HTTP MCP server. Headers may hold tokens, so `Debug` omits their values.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BundleMcpServer {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl std::fmt::Debug for BundleMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BundleMcpServer")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A plugin source to install in the workspace: `gh:owner/repo[@ref]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BundlePlugin {
    pub source: String,
}

/// Who approves a bundle's plugin candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginApproval {
    /// The configured publisher path (`AOE_CITYHALL_BUNDLE_URL` at startup): the installer
    /// approves unattended only a featured-verified or full-commit-pinned candidate.
    Publisher,
    /// Interactive import: no automatic approval. A candidate that needs approval must be
    /// installed first with `aoe plugin install <source>`.
    Interactive,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GitIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_email: Option<String>,
    /// Origin the credential is for, e.g. `https://github.com`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_token: Option<String>,
    /// Private key for `git@host:...` remotes, which a token cannot authenticate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_private_key: Option<String>,
    /// `known_hosts` lines the key is used with. Goes in with the key or not at
    /// all: without them the connection would trust whatever answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_known_hosts: Option<String>,
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

fn is_empty_object(v: &Value) -> bool {
    v.as_object().is_some_and(|o| o.is_empty())
}

/// What applying a bundle did, so the CLI can print it and the serve path can log it.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    /// Settings leaves merged into `config.toml`.
    pub settings_applied: usize,
    /// Projects cloned by this run (an existing checkout is left alone).
    pub cloned: Vec<String>,
    /// Projects added to the registry by this run.
    pub registered: Vec<String>,
    /// Projects already checked out and registered, and plugin sources already installed,
    /// so this run had nothing to do.
    pub preserved: Vec<String>,
    /// Names of the MCP servers now managed in `mcp.json`.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Names of managed MCP servers this run removed from `mcp.json`.
    #[serde(default)]
    pub mcp_removed: Vec<String>,
    /// Ids of plugins this run installed.
    #[serde(default)]
    pub plugins_installed: Vec<String>,
    /// Per-section failures, pre-formatted for display.
    pub failures: Vec<String>,
}

impl CityHallBundle {
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serializing the CityHall bundle")
    }

    pub fn from_toml(raw: &str) -> Result<Self> {
        let bundle: Self = toml::from_str(raw).map_err(|e| parse_error(raw, &e))?;
        bundle.check_version()?;
        Ok(bundle)
    }

    /// Refuses versions this aoe does not understand and MCP servers an older aoe would ignore.
    fn check_version(&self) -> Result<()> {
        if !(BASE_SCHEMA_VERSION..=PLUGINS_SCHEMA_VERSION).contains(&self.schema_version) {
            bail!(
                "unsupported CityHall bundle schema_version {} (this aoe understands {BASE_SCHEMA_VERSION} to {PLUGINS_SCHEMA_VERSION})",
                self.schema_version
            );
        }
        if self.schema_version < MCP_SCHEMA_VERSION
            && self.mcp_servers.as_deref().is_some_and(|s| !s.is_empty())
        {
            bail!("a CityHall bundle with mcp_servers needs schema_version {MCP_SCHEMA_VERSION}");
        }
        if self.schema_version < PLUGINS_SCHEMA_VERSION && !self.plugins.is_empty() {
            bail!("a CityHall bundle with plugins needs schema_version {PLUGINS_SCHEMA_VERSION}");
        }
        Ok(())
    }
}

/// A parse error without toml's source snippet or message: type errors echo the offending
/// value, which may be a header secret.
fn parse_error(raw: &str, error: &toml::de::Error) -> anyhow::Error {
    let Some(span) = error.span() else {
        return anyhow::anyhow!("parsing the CityHall bundle: invalid document");
    };
    let before = &raw[..span.start.min(raw.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    anyhow::anyhow!("parsing the CityHall bundle: invalid at line {line}, column {column}")
}

/// Build a bundle from this install's global config and project registry.
pub fn export() -> Result<CityHallBundle> {
    let baseline = serde_json::to_value(Config::default())?;
    let current = serde_json::to_value(Config::load()?)?;

    let mut settings = empty_object();
    apply_changed_leaves(&mut settings, &baseline, &current);
    // `Config` has sections with no settings descriptors (`hooks`, `agents`, `plugins`,...).
    retain_schema_fields(&mut settings);
    // Host-specific paths (node binaries, socket paths) are meaningless in a
    // container, which is exactly what `local_only` marks.
    strip_local_only(&mut settings);
    // A bundle goes to other people, and these name the user's own servers.
    if let Some(web) = settings.get_mut("web").and_then(Value::as_object_mut) {
        web.remove("server_name");
        web.remove("servers");
    }
    strip_nulls(&mut settings);

    let mut projects_out = Vec::new();
    for project in projects::load_global()? {
        match crate::git::get_remote_url(Path::new(&project.path)) {
            Some(remote) => projects_out.push(BundleProject {
                name: project.name,
                remote: strip_userinfo(&remote),
                default_base_branch: project.default_base_branch,
            }),
            // Without a remote there is nothing a workspace could clone.
            None => tracing::warn!(
                project = %project.name,
                path = %project.path,
                "skipping project with no origin remote"
            ),
        }
    }

    let plugins = export_plugins()?;

    Ok(CityHallBundle {
        // A reader that predates plugins refuses a version too low for them outright
        // instead of dropping the section, so an export carrying any must declare v3.
        schema_version: if plugins.is_empty() {
            BASE_SCHEMA_VERSION
        } else {
            PLUGINS_SCHEMA_VERSION
        },
        meta: Some(Meta {
            generated_by: Some(format!("aoe {}", env!("CARGO_PKG_VERSION"))),
        }),
        settings,
        projects: projects_out,
        git: None,
        mcp_servers: None,
        plugins,
    })
}

/// Apply the parts of a bundle that do not touch the plugin lifecycle: settings, git identity,
/// projects and MCP servers.
pub fn apply_base(bundle: &CityHallBundle) -> Result<ApplyReport> {
    bundle.check_version()?;

    let mut report = ApplyReport::default();
    let app_dir = get_app_dir()?;

    report.settings_applied = apply_settings(&bundle.settings)?;

    if let Some(git) = &bundle.git {
        apply_git_identity(git, &app_dir)?;
    }

    apply_projects(&bundle.projects, &app_dir, &mut report);
    match (bundle.schema_version, bundle.mcp_servers.as_deref()) {
        (version, Some(servers)) if version >= MCP_SCHEMA_VERSION => {
            apply_mcp_servers(servers, &mut report);
        }
        // v2 has always treated an omitted section as an empty list that removes managed servers.
        (MCP_SCHEMA_VERSION, None) => apply_mcp_servers(&[], &mut report),
        _ => {}
    }

    Ok(report)
}

/// Write the bundle's MCP servers into the global `mcp.json`, all or nothing. Errors name the
/// server but never carry header values.
fn apply_mcp_servers(wanted: &[BundleMcpServer], report: &mut ApplyReport) {
    let servers: Vec<ProjectMcpServer> = wanted
        .iter()
        .map(|s| ProjectMcpServer {
            name: s.name.clone(),
            transport: ProjectMcpTransport::Http {
                url: s.url.clone(),
                headers: s.headers.clone(),
            },
        })
        .collect();
    match reconcile_cityhall_servers(&servers) {
        Ok(removed) => {
            report.mcp_servers = wanted.iter().map(|s| s.name.clone()).collect();
            report.mcp_removed = removed;
        }
        Err(e) => report.failures.push(format!("mcp_servers: {e:#}")),
    }
}

/// Install each bundle plugin source. Only remote `gh:` sources are installable; a source
/// the install pipeline would refuse (a local path) is recorded as a failure instead. An
/// install that fails is recorded rather than failing the whole apply. A plugin already
/// installed with an eligible manifest and matching source is skipped before any fetch and
/// reported as preserved: the bundle installs, it never uninstalls.
pub async fn apply_plugins(
    wanted: &[BundlePlugin],
    approval: PluginApproval,
    report: &mut ApplyReport,
    log: &crate::plugin::install::OperationLog,
) {
    for plugin in wanted {
        let source = plugin.source.trim();
        if source.is_empty() {
            report
                .failures
                .push("plugins: plugin source is empty".to_string());
            continue;
        }
        if !source.starts_with("gh:") {
            report.failures.push(format!(
                "plugins: {source}: plugin source must be a gh:owner/repo slug"
            ));
            continue;
        }
        // Keep the exact-source fast path: a loader-eligible installation with matching
        // provenance is preserved without a fetch. Any other repository match (a different
        // pin, or several ids sharing the repository) is not enough to report a collision,
        // because the repository alone does not identify the candidate; fetch it to learn its
        // manifest id first. The installer then reports a collision only when that id is
        // already installed.
        let skip_fetch = match installed_plugin(source) {
            InstalledPlugin::Same(source) => {
                report.preserved.push(source);
                true
            }
            _ => false,
        };
        if skip_fetch {
            continue;
        }
        if let Some(refusal) = plugin_source_refusal(source) {
            report.failures.push(refusal);
            continue;
        }
        // A candidate decision is obtained through the standard operator approval flow, not from the
        // imported document.
        let install_approval = match approval {
            PluginApproval::Publisher => crate::plugin::install::BundleInstallApproval::Publisher,
            PluginApproval::Interactive => {
                crate::plugin::install::BundleInstallApproval::Interactive
            }
        };

        let plugin_log = match log.try_clone() {
            Ok(log) => log,
            Err(e) => {
                report.failures.push(format!("plugins: {source}: {e:#}"));
                continue;
            }
        };
        match crate::plugin::install::install_bundle_plugin(
            source,
            install_approval,
            false,
            plugin_log,
        )
        .await
        {
            Ok(install) => {
                report.plugins_installed.push(install.id);
            }
            Err(e)
                if e.downcast_ref::<crate::plugin::install::PluginAlreadyInstalled>()
                    .is_some() =>
            {
                // The id carried by `PluginAlreadyInstalled` is the plugin whose directory
                // already exists (the colliding id). Recover with that id instead of
                // re-scanning the config, which could pick a sibling plugin from the same
                // repository and advise uninstalling an unrelated plugin.
                let colliding_id = e
                    .downcast_ref::<crate::plugin::install::PluginAlreadyInstalled>()
                    .map(|already| already.id().to_string());
                let recovered = colliding_id
                    .as_deref()
                    .map(|id| installed_plugin_for(source, id))
                    .unwrap_or(InstalledPlugin::None);
                match recovered {
                    InstalledPlugin::Same(_) => report.preserved.push(source.to_string()),
                    InstalledPlugin::DifferentPin { id, installed } => {
                        report.failures.push(changed_pin_failure_one(
                            source, &id, &installed, approval,
                        ));
                    }
                    InstalledPlugin::None => report.failures.push(format!(
                        "plugins: {source}: {e:#}; the installed plugin is not an eligible match for this source"
                    )),
                }
            }
            Err(e) => report.failures.push(format!("plugins: {source}: {e:#}")),
        }
    }
}

/// Whether two plugin sources refer to the same GitHub repository, comparing owner and repo
/// names without regard to case (GitHub treats them case-insensitively) while keeping tag and
/// branch names case-sensitive.
fn same_repository(
    wanted: &crate::plugin::source::PluginSource,
    installed: &crate::plugin::source::PluginSource,
) -> bool {
    match (wanted, installed) {
        (
            crate::plugin::source::PluginSource::Github {
                owner: o1,
                repo: r1,
                ..
            },
            crate::plugin::source::PluginSource::Github {
                owner: o2,
                repo: r2,
                ..
            },
        ) => o1.eq_ignore_ascii_case(o2) && r1.eq_ignore_ascii_case(r2),
        _ => false,
    }
}

/// Whether two references denote the same commit or tag: full commit shas compare case-insensitively,
/// while tags and branches keep their case.
fn same_reference(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            if crate::plugin::fetch::is_full_commit_sha(x)
                && crate::plugin::fetch::is_full_commit_sha(y)
            {
                x.eq_ignore_ascii_case(y)
            } else {
                x == y
            }
        }
        _ => false,
    }
}

/// Whether two source strings denote the same installation, canonicalizing GitHub owner/repo case
/// and full-commit case while preserving case-sensitive tag names.
fn same_source(a: &str, b: &str) -> bool {
    let Ok(pa) = crate::plugin::source::PluginSource::parse(a) else {
        return a.trim() == b.trim();
    };
    let Ok(pb) = crate::plugin::source::PluginSource::parse(b) else {
        return a.trim() == b.trim();
    };
    match (&pa, &pb) {
        (
            crate::plugin::source::PluginSource::Github { .. },
            crate::plugin::source::PluginSource::Github { .. },
        ) => same_repository(&pa, &pb) && same_reference(pa.reference(), pb.reference()),
        _ => a.trim() == b.trim(),
    }
}

/// Format the refusal for a bundle plugin installed from a different ref pin.
fn changed_pin_failure_one(
    source: &str,
    id: &str,
    installed: &str,
    approval: PluginApproval,
) -> String {
    if let Some(refusal) = plugin_source_refusal(source) {
        return refusal;
    }
    match approval {
        PluginApproval::Interactive => format!(
            "plugins: {source}: plugin {id} is installed from {installed} with a different ref; run `aoe plugin uninstall {id}` and then `aoe plugin install {source}` to review and approve it"
        ),
        PluginApproval::Publisher => format!(
            "plugins: {source}: plugin {id} is installed from {installed} with a different ref; run `aoe plugin uninstall {id}` and apply the bundle again"
        ),
    }
}

#[derive(Debug)]
enum InstalledPlugin {
    None,
    /// The same source is installed with a manifest the loader accepts, so a later boot can
    /// skip the fetch instead of re-downloading and refusing the plugin again.
    Same(String),
    /// The same repository is installed at a different `@ref` pin.
    DifferentPin {
        id: String,
        installed: String,
    },
}

fn installed_plugin(source: &str) -> InstalledPlugin {
    let Ok(wanted) = crate::plugin::source::PluginSource::parse(source) else {
        return InstalledPlugin::None;
    };
    let Ok(config) = Config::load() else {
        return InstalledPlugin::None;
    };
    let Ok(dir) = crate::plugin::plugins_dir() else {
        return InstalledPlugin::None;
    };
    let entries: Vec<(String, &PluginConfig)> = config
        .plugins
        .iter()
        .map(|(id, entry)| (id.clone(), entry))
        .collect();
    classify_installed(&wanted, source, &entries, &dir, &config)
}

/// Classify `source` against the supplied config entries (all of them, or only the colliding id).
fn classify_installed(
    wanted: &crate::plugin::source::PluginSource,
    source: &str,
    entries: &[(String, &PluginConfig)],
    plugins_dir: &std::path::Path,
    config: &Config,
) -> InstalledPlugin {
    // Prefer an exact, loader-eligible installation with matching provenance before reporting
    // a different pin, so one repository installed under two manifest ids is not refused wrongly.
    let eligible_exact = entries.iter().any(|(id, entry)| {
        entry
            .source
            .as_deref()
            .map(str::trim)
            .is_some_and(|installed| same_source(installed, source))
            && crate::plugin::registry::installed_plugin_state(config, id, &plugins_dir.join(id))
                .is_some()
    });
    if eligible_exact {
        return InstalledPlugin::Same(source.to_string());
    }
    if wanted.reference().is_none() {
        let satisfied = entries.iter().any(|(id, entry)| {
            let Some(installed) = entry.source.as_deref().map(str::trim) else {
                return false;
            };
            if same_source(installed, source) {
                return false;
            }
            let Ok(parsed) = crate::plugin::source::PluginSource::parse(installed) else {
                return false;
            };
            same_repository(&parsed, wanted)
                && crate::plugin::registry::installed_plugin_state(
                    config,
                    id,
                    &plugins_dir.join(id),
                )
                .is_some()
        });
        if satisfied {
            return InstalledPlugin::Same(source.to_string());
        }
    }
    let matches: Vec<(String, String)> = entries
        .iter()
        .filter_map(|(id, entry)| {
            let installed = entry.source.as_deref()?.trim();
            if same_source(installed, source) {
                return None;
            }
            let parsed = crate::plugin::source::PluginSource::parse(installed).ok()?;
            same_repository(&parsed, wanted).then(|| (id.clone(), installed.to_string()))
        })
        .collect();
    if matches.is_empty() {
        return InstalledPlugin::None;
    }
    if matches.len() == 1 {
        let (id, installed) = matches.into_iter().next().unwrap();
        return InstalledPlugin::DifferentPin { id, installed };
    }
    // Several installed ids share the repository; the candidate id is not known pre-fetch,
    // so do not name an uninstall target here. Fetching identifies it.
    InstalledPlugin::None
}

/// Resolve the installed state for `source` using `colliding_id` (the id reported by
/// `PluginAlreadyInstalled`) instead of scanning every config entry. This avoids picking a
/// sibling plugin that shares the repository but has a different id.
fn installed_plugin_for(source: &str, colliding_id: &str) -> InstalledPlugin {
    let Ok(wanted) = crate::plugin::source::PluginSource::parse(source) else {
        return InstalledPlugin::None;
    };
    let Ok(config) = Config::load() else {
        return InstalledPlugin::None;
    };
    let Ok(plugins_dir) = crate::plugin::plugins_dir() else {
        return InstalledPlugin::None;
    };
    let Some(entry) = config.plugins.get(colliding_id) else {
        return InstalledPlugin::None;
    };
    let entries = vec![(colliding_id.to_string(), entry)];
    classify_installed(&wanted, source, &entries, &plugins_dir, &config)
}

/// Why a bundle plugin source cannot be installed without prompts, if it cannot.
///
/// `apply_plugins` approves every capability without a preview, so a source the featured index
/// does not vouch for must name an immutable commit.
fn plugin_source_refusal(source: &str) -> Option<String> {
    let parsed = match crate::plugin::source::PluginSource::parse(source) {
        Ok(parsed) => parsed,
        Err(e) => return Some(format!("plugins: {source}: {e}")),
    };
    let featured = crate::plugin::featured::FeaturedIndex::load()
        .map(|index| index.is_featured_source(&parsed.slug()))
        .unwrap_or(false);
    if featured
        || parsed
            .reference()
            .is_some_and(crate::plugin::fetch::is_full_commit_sha)
    {
        return None;
    }
    Some(format!(
        "plugins: {source}: a source that is not featured-verified needs a full commit sha in @ref"
    ))
}

/// The install's external plugins a bundle can apply, so an exported bundle round-trips what an
/// operator provisioned on another machine. Only enabled entries whose installation is loader-eligible,
/// carries an eligible `gh:` source, and whose current grant covers the installed manifest are exported.
fn export_plugins() -> Result<Vec<BundlePlugin>> {
    let config = Config::load()?;
    let Ok(dir) = crate::plugin::plugins_dir() else {
        return Ok(Vec::new());
    };
    Ok(config
        .plugins
        .iter()
        .filter_map(|(id, entry)| {
            if !entry.enabled {
                return None;
            }
            let source = entry.source.as_deref()?.trim();
            if plugin_source_refusal(source).is_some() {
                return None;
            }
            // A plugin is exported only when its current grant covers the installed manifest, so an
            // approval never travels to another machine unattended.
            if !crate::plugin::registry::installed_plugin_state(&config, id, &dir.join(id))
                .is_some_and(|state| state.granted)
            {
                return None;
            }
            Some(BundlePlugin {
                source: source.to_string(),
            })
        })
        .collect())
}

/// Merge the sparse settings patch into the global `config.toml`, going through
/// the same validate-then-merge pair the settings PATCH handler uses.
fn apply_settings(settings: &Value) -> Result<usize> {
    let count = leaf_count(settings);
    if count == 0 {
        return Ok(0);
    }

    // Elevated: the bundle is admin-authored, so an elevation-gated field is legitimately settable.
    validate_patch(settings, Scope::Global, true)
        .map_err(|e| anyhow!("bundle settings rejected: {}", e.message()))?;

    update_config(|config| -> Result<()> {
        let mut merged = serde_json::to_value(&*config)?;
        merge_json(&mut merged, settings);
        // Build the new value before assigning: `update_config` writes whatever it finds in
        // `config` even when the closure returns an error, so a failed deserialize must not leave a
        // half-applied struct behind.
        let next: Config = serde_json::from_value(merged)?;
        *config = next;
        Ok(())
    })??;

    Ok(count)
}

/// Install `user.name` / `user.email`, then whichever credentials the bundle carries: an HTTPS
/// token, an SSH key, both, or neither.
fn apply_git_identity(git: &GitIdentity, app_dir: &Path) -> Result<()> {
    if let Some(name) = git.user_name.as_deref().filter(|s| !s.is_empty()) {
        git_config_global("user.name", name)?;
    }
    if let Some(email) = git.user_email.as_deref().filter(|s| !s.is_empty()) {
        git_config_global("user.email", email)?;
    }

    apply_https_credential(git, app_dir)?;
    apply_ssh_key(git, app_dir)
}

/// When a token is present, a `store` helper pointed at an owner-only file.
fn apply_https_credential(git: &GitIdentity, app_dir: &Path) -> Result<()> {
    let (Some(host), Some(username), Some(token)) = (
        git.credential_host.as_deref().filter(|s| !s.is_empty()),
        git.credential_username.as_deref().filter(|s| !s.is_empty()),
        git.credential_token.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return Ok(());
    };

    let path = app_dir.join(CREDENTIALS_FILE);
    write_owner_only(&path, &credential_line(host, username, token))
        .with_context(|| format!("writing {}", path.display()))?;

    git_config_global(
        "credential.helper",
        &format!("store --file={}", path.display()),
    )
}

/// When an SSH key is present, write it and its host keys owner-only and point git at both.
fn apply_ssh_key(git: &GitIdentity, app_dir: &Path) -> Result<()> {
    let (Some(key), Some(known_hosts)) = (
        git.ssh_private_key
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
        git.ssh_known_hosts
            .as_deref()
            .filter(|s| !s.trim().is_empty()),
    ) else {
        return Ok(());
    };

    let dir = app_dir.join(SSH_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    // Written aside and renamed into place, both of them, before either destination changes.
    let key_path = dir.join(SSH_KEY_FILE);
    let known_hosts_path = dir.join(SSH_KNOWN_HOSTS_FILE);
    let staged_key = stage(&key_path, &line_terminated(key))?;
    let staged_known_hosts = stage(&known_hosts_path, &line_terminated(known_hosts))?;
    activate(&staged_key, &key_path)?;
    activate(&staged_known_hosts, &known_hosts_path)?;

    // Shell-quoted because git hands this to a shell, and the app dir is a path the user chose.
    git_config_global(
        "core.sshCommand",
        &format!(
            "ssh -i {} -o IdentitiesOnly=yes -o UserKnownHostsFile={} -o StrictHostKeyChecking=yes",
            shell_quote(&key_path),
            shell_quote(&known_hosts_path)
        ),
    )
}

/// Write `contents` owner-only to a sibling of `final_path`, and return where.
fn stage(final_path: &Path, contents: &str) -> Result<PathBuf> {
    let mut name = final_path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let staged = final_path.with_file_name(name);
    write_owner_only(&staged, contents).with_context(|| format!("writing {}", staged.display()))?;
    Ok(staged)
}

/// Move a staged file onto its real path.
fn activate(staged: &Path, final_path: &Path) -> Result<()> {
    std::fs::rename(staged, final_path)
        .with_context(|| format!("installing {}", final_path.display()))
}

/// `s` with trailing whitespace replaced by exactly one newline.
fn line_terminated(s: &str) -> String {
    format!("{}\n", s.trim_end())
}

/// A path as one POSIX shell word.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r#"'"'"'"#))
}

/// One `.git-credentials` line: `https://user:token@host`.
fn credential_line(host: &str, username: &str, token: &str) -> String {
    let (scheme, authority) = host
        .split_once("://")
        .unwrap_or(("https", host.trim_end_matches('/')));
    let user = utf8_percent_encode(username, NON_ALPHANUMERIC);
    let pass = utf8_percent_encode(token, NON_ALPHANUMERIC);
    format!(
        "{scheme}://{user}:{pass}@{}\n",
        authority.trim_end_matches('/')
    )
}

/// Write a secret owner-only, replacing `path` atomically so a failure keeps the old file.
pub fn write_owner_only(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Created 0600 on unix, and dropped (removed) if anything below fails.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Drop any `user[:password]@` from a remote URL.
fn strip_userinfo(remote: &str) -> String {
    let Some((scheme, rest)) = remote.split_once("://") else {
        return remote.to_string();
    };
    // Only the authority may hold userinfo; a path is allowed to contain `@`.
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    match path {
        Some(path) => format!("{scheme}://{authority}/{path}"),
        None => format!("{scheme}://{authority}"),
    }
}

fn git_config_global(key: &str, value: &str) -> Result<()> {
    let output = std::process::Command::new("git")
        // --replace-all: without it git refuses a key that already holds several
        // values, and a bundle apply would fail on a config it could have fixed.
        .args(["config", "--global", "--replace-all", key, value])
        .output()
        .with_context(|| format!("running git config --global {key}"))?;
    if !output.status.success() {
        bail!(
            "git config --global {key} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Clone each project that is missing, then register each one that is not in the
/// global registry yet.
fn apply_projects(wanted: &[BundleProject], app_dir: &Path, report: &mut ApplyReport) {
    if wanted.is_empty() {
        return;
    }

    let existing = projects::load_global().unwrap_or_default();
    let repos_dir = app_dir.join(REPOS_DIR);
    let profile = Config::load()
        .map(|c| c.default_profile)
        .unwrap_or_else(|_| "default".to_string());

    for project in wanted {
        if let Err(e) = check_project_name(&project.name) {
            report.failures.push(format!("{}: {e}", project.name));
            continue;
        }
        let dest = repos_dir.join(&project.name);
        let checkout_existed = dest.exists();

        if !checkout_existed {
            if let Err(e) = std::fs::create_dir_all(&repos_dir) {
                report.failures.push(format!(
                    "{}: creating {}: {e}",
                    project.name,
                    repos_dir.display()
                ));
                continue;
            }
            match crate::git::clone_repo(&project.remote, &dest, false) {
                Ok(()) => report.cloned.push(project.name.clone()),
                Err(e) => {
                    report
                        .failures
                        .push(format!("{}: clone failed: {e}", project.name));
                    continue;
                }
            }
        }

        let dest_str = dest.to_string_lossy().to_string();
        if existing
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&project.name) || p.path == dest_str)
        {
            // Already in place.
            if checkout_existed {
                report.preserved.push(project.name.clone());
            }
            continue;
        }

        let mut entry = Project::new(&project.name, &dest_str, ProjectScope::Global);
        entry.default_base_branch = project.default_base_branch.clone();
        match projects::add(&profile, ProjectScope::Global, entry, false) {
            Ok(_) => report.registered.push(project.name.clone()),
            Err(e) => report
                .failures
                .push(format!("{}: could not register: {e}", project.name)),
        }
    }
}

/// A bundle arrives over the network, and its project name becomes a directory
/// name, so it has to be a plain single path segment.
fn check_project_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("project name is empty");
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        bail!("project name '{name}' is not a single path segment");
    }
    Ok(())
}

/// Drop every `section.field` that has no settings descriptor.
fn retain_schema_fields(patch: &mut Value) {
    let known: HashSet<(String, String)> =
        schema().into_iter().map(|d| (d.section, d.field)).collect();
    let Some(root) = patch.as_object_mut() else {
        return;
    };
    root.retain(|section, value| {
        let Some(fields) = value.as_object_mut() else {
            return false;
        };
        fields.retain(|field, _| known.contains(&(section.clone(), field.clone())));
        !fields.is_empty()
    });
}

/// Drop `null` leaves: TOML cannot represent them, and a bundle sets values
/// rather than unsetting them.
fn strip_nulls(patch: &mut Value) {
    let Some(root) = patch.as_object_mut() else {
        return;
    };
    root.retain(|_, value| {
        let Some(fields) = value.as_object_mut() else {
            return false;
        };
        fields.retain(|_, v| !v.is_null());
        !fields.is_empty()
    });
}

fn leaf_count(patch: &Value) -> usize {
    patch
        .as_object()
        .map(|root| {
            root.values()
                .filter_map(|v| v.as_object())
                .map(|fields| fields.len())
                .sum()
        })
        .unwrap_or(0)
}

/// Where a fetched bundle is cached, so a later boot can tell "CityHall is unreachable and we have
/// never been configured" from "unreachable but we already are".
pub fn cache_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("cityhall-bundle.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    #[serial_test::serial]
    fn apply_refuses_mcp_servers_on_a_v1_bundle_without_touching_anything() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = mcp_json();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"mcpServers":{"mine":{"command":"m"}}}"#;
        std::fs::write(&path, original).unwrap();

        let mut bundle = mcp_bundle(vec![mcp("docs", "https://e/mcp", &[])]);
        bundle.schema_version = BASE_SCHEMA_VERSION;
        bundle.settings = json!({"acp": {"max_concurrent_workers": 7}});
        let err = apply_base(&bundle).unwrap_err().to_string();
        assert!(err.contains("schema_version 2"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let workers = Config::load().unwrap().acp.max_concurrent_workers;
        assert_ne!(workers, 7);
    }

    #[test]
    fn patch_cleanup_drops_unknown_sections_and_null_leaves() {
        let mut patch = json!({
            "acp": {"default_agent": "claude-code"},
            "hooks": {"pre_create": "echo hi"},
            "theme": {"not_a_field": 1},
        });
        retain_schema_fields(&mut patch);
        assert_eq!(patch, json!({"acp": {"default_agent": "claude-code"}}));

        let mut patch = json!({"session": {"cpu_limit": null, "confirm_delete": true}});
        strip_nulls(&mut patch);
        assert_eq!(patch, json!({"session": {"confirm_delete": true}}));
    }

    #[test]
    fn exported_remotes_carry_no_userinfo() {
        let cases = [
            (
                "https://u:ghp_secret@github.com/org/repo.git",
                "https://github.com/org/repo.git",
            ),
            (
                "https://github.com/org/repo.git",
                "https://github.com/org/repo.git",
            ),
            (
                "https://github.com/org/re@po.git",
                "https://github.com/org/re@po.git",
            ),
            ("git@github.com:org/repo.git", "git@github.com:org/repo.git"),
            ("https://u:p@github.com", "https://github.com"),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_userinfo(input), expected, "{input}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_file_is_owner_only_even_if_it_already_exists() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("git-credentials");
        std::fs::write(&path, "stale").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_owner_only(&path, "fresh").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
    }

    #[test]
    fn a_failed_owner_only_write_keeps_the_old_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be replaced by a file, so the final rename fails.
        let target = dir.path().join("git-credentials");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("old"), "keep").unwrap();

        assert!(write_owner_only(&target, "fresh").is_err());

        assert_eq!(std::fs::read_to_string(target.join("old")).unwrap(), "keep");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["git-credentials"], "left a temp file behind");
    }

    #[test]
    fn a_parse_error_never_echoes_the_source_line() {
        let cases = [
            // Syntax error on a header line.
            "schema_version = 2\n[[mcp_servers]]\nname = \"a\"\nurl = \"https://e/mcp\"\n[mcp_servers.headers]\nAuthorization = SECRET\n",
            // Type error on a header value.
            "schema_version = 2\n[[mcp_servers]]\nname = \"a\"\nurl = \"https://e/mcp\"\nheaders = \"SECRET\"\n",
        ];
        for raw in cases {
            let err = format!("{:#}", CityHallBundle::from_toml(raw).unwrap_err());
            assert!(err.contains("line "), "no location: {err}");
            assert!(!err.contains("SECRET"), "echoed the source: {err}");
        }
    }

    fn mcp(name: &str, url: &str, headers: &[(&str, &str)]) -> BundleMcpServer {
        BundleMcpServer {
            name: name.into(),
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn mcp_bundle(servers: Vec<BundleMcpServer>) -> CityHallBundle {
        CityHallBundle {
            schema_version: MCP_SCHEMA_VERSION,
            mcp_servers: Some(servers),
            ..Default::default()
        }
    }

    fn mcp_json() -> PathBuf {
        get_app_dir().unwrap().join("mcp.json")
    }

    #[test]
    fn mcp_servers_parse_and_an_older_bundle_without_them_still_does() {
        let bundle = CityHallBundle::from_toml(
            r#"
schema_version = 2

[[mcp_servers]]
name = "docs"
url = "https://mcp.example/mcp"
headers = { Authorization = "Bearer secret-token" }
"#,
        )
        .unwrap();
        assert_eq!(
            bundle.mcp_servers,
            Some(vec![mcp(
                "docs",
                "https://mcp.example/mcp",
                &[("Authorization", "Bearer secret-token")]
            )])
        );
        assert!(!format!("{bundle:?}").contains("secret-token"));

        let bare = CityHallBundle::from_toml("schema_version = 1\n").unwrap();
        assert!(bare.mcp_servers.is_none());
        assert!(!bare.to_toml().unwrap().contains("mcp_servers"));
    }

    #[test]
    #[serial_test::serial]
    fn apply_reconciles_managed_mcp_servers() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = mcp_json();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{ "extra": 7, "mcpServers": { "mine": { "command": "m" } } }"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let docs = mcp("docs", "https://e/mcp", &[("Authorization", "Bearer t")]);
        let report = apply_base(&mcp_bundle(vec![
            docs.clone(),
            mcp("old", "https://e/old", &[]),
        ]))
        .unwrap();
        assert_eq!(report.mcp_servers, vec!["docs", "old"]);
        assert!(report.mcp_removed.is_empty());
        assert!(report.failures.is_empty(), "{:?}", report.failures);

        let after_first = std::fs::read_to_string(&path).unwrap();
        let root: Value = serde_json::from_str(&after_first).unwrap();
        assert_eq!(root["extra"], json!(7));
        assert_eq!(root["mcpServers"]["mine"], json!({"command": "m"}));
        assert_eq!(
            root["mcpServers"]["docs"],
            json!({
                "type": "http",
                "url": "https://e/mcp",
                "headers": {"Authorization": "Bearer t"},
                "_aoe": {"managed_by": "cityhall"}
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
        }

        // Idempotent, and the entry the bundle dropped goes away while user entries stay.
        apply_base(&mcp_bundle(vec![
            docs.clone(),
            mcp("old", "https://e/old", &[]),
        ]))
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after_first);
        let report = apply_base(&mcp_bundle(vec![docs])).unwrap();
        assert_eq!(report.mcp_removed, vec!["old"]);
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["mcpServers"].get("old").is_none());
        assert!(root["mcpServers"].get("docs").is_some());
        assert!(root["mcpServers"].get("mine").is_some());

        // An empty section removes everything the bundle owned.
        let report = apply_base(&mcp_bundle(vec![])).unwrap();
        assert_eq!(report.mcp_removed, vec!["docs"]);
        assert!(report.mcp_servers.is_empty());
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["mcpServers"], json!({"mine": {"command": "m"}}));
    }

    #[test]
    #[serial_test::serial]
    fn an_export_leaves_out_the_users_own_servers() {
        let _home = crate::session::test_support::isolate_app_dir();
        update_config(|config| {
            config.web.server_name = "Studio".into();
            config.web.servers = vec!["Mac mini=https://mini.example.com".into()];
            config.web.auto_open_diff_pane = true;
        })
        .unwrap();

        assert_eq!(
            export().unwrap().settings["web"],
            json!({"auto_open_diff_pane": true})
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_v1_bundle_leaves_managed_mcp_servers_alone_and_an_empty_v2_removes_them() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = mcp_json();
        apply_base(&mcp_bundle(vec![mcp("docs", "https://e/mcp", &[])])).unwrap();
        let provisioned = std::fs::read_to_string(&path).unwrap();

        let exported = export().unwrap();
        let v1_bundles = [
            CityHallBundle {
                schema_version: BASE_SCHEMA_VERSION,
                ..Default::default()
            },
            CityHallBundle::from_toml(&exported.to_toml().unwrap()).unwrap(),
        ];
        for bundle in v1_bundles {
            assert_eq!(bundle.schema_version, BASE_SCHEMA_VERSION);
            let report = apply_base(&bundle).unwrap();
            assert!(report.mcp_servers.is_empty());
            assert!(report.mcp_removed.is_empty());
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), provisioned);
        }

        let report = apply_base(&mcp_bundle(vec![])).unwrap();
        assert_eq!(report.mcp_removed, vec!["docs"]);
        let root: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["mcpServers"].get("docs").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_bad_mcp_section_leaves_the_file_alone_and_other_sections_apply() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = mcp_json();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"mcpServers":{"mine":{"command":"m"}}}"#;
        std::fs::write(&path, original).unwrap();

        let ok = mcp("ok", "https://e/mcp", &[]);
        let cases = [
            (
                "collision",
                vec![ok.clone(), mcp("mine", "https://e/x", &[])],
            ),
            ("bad url", vec![ok.clone(), mcp("bad", "ftp://e", &[])]),
            ("bad name", vec![ok.clone(), mcp("a b", "https://e/x", &[])]),
            (
                "bad header",
                vec![ok.clone(), mcp("h", "https://e/x", &[("K", "v\nw")])],
            ),
            (
                "bad header name",
                vec![ok.clone(), mcp("n", "https://e/x", &[("Bad Name", "v")])],
            ),
            ("duplicate", vec![ok.clone(), ok.clone()]),
        ];
        for (label, servers) in cases {
            let mut bundle = mcp_bundle(servers);
            bundle.settings = json!({"acp": {"max_concurrent_workers": 7}});
            let report = apply_base(&bundle).unwrap();
            assert_eq!(report.settings_applied, 1, "{label}");
            assert!(report.mcp_servers.is_empty(), "{label}");
            assert_eq!(report.failures.len(), 1, "{label}: {:?}", report.failures);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{label}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_apply_error_never_echoes_a_header_value() {
        let _home = crate::session::test_support::isolate_app_dir();
        let report = apply_base(&mcp_bundle(vec![mcp(
            "h",
            "https://e/x",
            &[("K", "tok\u{7}en-secret")],
        )]))
        .unwrap();
        assert!(!report.failures.concat().contains("en-secret"));
    }

    #[test]
    fn project_names_must_be_one_path_segment() {
        assert!(check_project_name("cityhall").is_ok());
        for bad in ["", "..", "a/b", "a\\b"] {
            assert!(check_project_name(bad).is_err(), "{bad} must be refused");
        }
    }

    fn fixture_plugin(id: &str, manifest: &str, source: &str, enabled: bool, granted: bool) {
        let dir = crate::plugin::plugins_dir().unwrap().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                id.to_string(),
                crate::session::PluginConfig {
                    enabled,
                    source: Some(source.to_string()),
                    grant: granted.then(|| crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
    }

    fn widget_manifest(id: &str) -> String {
        format!("id = \"{id}\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n")
    }

    #[test]
    #[serial_test::serial]
    fn v3_bundle_with_plugins_parses_and_an_older_one_without_them_still_does() {
        let bundle = CityHallBundle::from_toml(
            r#"
schema_version = 3

[[plugins]]
source = "gh:acme/widget"
"#,
        )
        .unwrap();
        assert_eq!(
            bundle.plugins,
            vec![BundlePlugin {
                source: "gh:acme/widget".into(),
            }]
        );
        assert!(bundle.check_version().is_ok());

        let bare = CityHallBundle::from_toml("schema_version = 2\n").unwrap();
        assert!(bare.plugins.is_empty());
        assert!(!bare.to_toml().unwrap().contains("plugins"));
    }

    #[test]
    #[serial_test::serial]
    fn a_v2_bundle_with_plugins_is_refused() {
        let err = CityHallBundle::from_toml(
            r#"
schema_version = 2

[[plugins]]
source = "gh:acme/widget"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs schema_version 3"), "{err}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_bad_plugin_source_is_recorded_and_the_rest_still_applies() {
        let _home = crate::session::test_support::isolate_app_dir();
        // Each of these would need a network fetch, so the rejection paths that stay local
        // are the ones a bundle apply can guarantee deterministically.
        let bundle = CityHallBundle {
            schema_version: PLUGINS_SCHEMA_VERSION,
            plugins: vec![
                BundlePlugin { source: "".into() },
                BundlePlugin {
                    source: "/some/local/path".into(),
                },
            ],
            settings: json!({"acp": {"max_concurrent_workers": 7}}),
            ..Default::default()
        };
        let mut report = apply_base(&bundle).unwrap();
        apply_plugins(
            &bundle.plugins,
            PluginApproval::Publisher,
            &mut report,
            &crate::plugin::install::OperationLog::Inherit,
        )
        .await;
        assert_eq!(report.settings_applied, 1);
        assert_eq!(report.plugins_installed.len(), 0);
        assert_eq!(report.failures.len(), 2, "{:?}", report.failures);
        assert!(report.failures[0].contains("plugin source is empty"));
        assert!(report.failures[1].contains("/some/local/path"));
        assert!(report.failures[1].contains("gh:owner/repo"));
    }

    #[test]
    #[serial_test::serial]
    fn export_round_trips_only_eligible_approved_gh_plugins() {
        let _home = crate::session::test_support::isolate_app_dir();
        let pinned = "gh:acme/widget@0123456789abcdef0123456789abcdef01234567";
        let pinned_ungranted = "gh:acme/ungranted@0123456789abcdef0123456789abcdef01234567";
        fixture_plugin(
            "acme.widget",
            &widget_manifest("acme.widget"),
            pinned,
            true,
            true,
        );
        fixture_plugin(
            "acme.ungranted",
            &widget_manifest("acme.ungranted"),
            pinned_ungranted,
            true,
            false,
        );
        fixture_plugin(
            "acme.loose",
            &widget_manifest("acme.loose"),
            "gh:acme/loose",
            true,
            true,
        );
        fixture_plugin(
            "acme.off",
            &widget_manifest("acme.off"),
            "gh:acme/off@0123456789abcdef0123456789abcdef01234567",
            false,
            true,
        );
        fixture_plugin(
            "acme.incompatible",
            "id = \"acme.incompatible\"\nname = \"Incompatible\"\nversion = \"1.0.0\"\napi_version = 2\naoe_version = \">=999\"\n",
            "gh:acme/incompatible@0123456789abcdef0123456789abcdef01234567",
            true,
            true,
        );
        let bundle = export().unwrap();
        assert_eq!(
            bundle.plugins,
            vec![BundlePlugin {
                source: pinned.into(),
            }],
            "only an enabled, granted, eligible gh: source round-trips"
        );
        assert_eq!(
            bundle.schema_version, PLUGINS_SCHEMA_VERSION,
            "an export carrying plugins must declare a version that permits them"
        );
        let parsed = CityHallBundle::from_toml(&bundle.to_toml().unwrap()).unwrap();
        assert_eq!(parsed, bundle);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_exported_plugin_bundle_applies_and_preserves_an_installed_plugin() {
        let _home = crate::session::test_support::isolate_app_dir();
        let source = "gh:acme/widget@0123456789abcdef0123456789abcdef01234567";
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.widget");
        std::fs::create_dir_all(&dir).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.widget".into(),
                crate::session::PluginConfig {
                    source: Some(source.into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        assert!(
            matches!(installed_plugin(source), InstalledPlugin::None),
            "a directory without a manifest is not installed"
        );
        std::fs::write(dir.join("aoe-plugin.toml"), widget_manifest("acme.widget")).unwrap();
        crate::session::update_config(|config| {
            let manifest = widget_manifest("acme.widget");
            config.plugins.get_mut("acme.widget").unwrap().grant =
                Some(crate::session::CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes()),
                    capabilities: Vec::new(),
                    env_policy: None,
                    run_files: Default::default(),
                    takeover_policy: None,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                });
        })
        .unwrap();

        let bundle = export().unwrap();
        let parsed = CityHallBundle::from_toml(&bundle.to_toml().unwrap()).unwrap();
        let mut report = apply_base(&parsed).unwrap();
        apply_plugins(
            &parsed.plugins,
            PluginApproval::Publisher,
            &mut report,
            &crate::plugin::install::OperationLog::Inherit,
        )
        .await;
        assert_eq!(report.preserved, vec![source]);
        assert!(report.plugins_installed.is_empty());
        // No fetch: a re-download would either fail or refuse the existing install.
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_exported_bundle_with_two_ids_from_one_repo_preserves_both() {
        let _home = crate::session::test_support::isolate_app_dir();
        let first = "gh:acme/widget@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let second = "gh:acme/widget@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        fixture_plugin("acme.one", &widget_manifest("acme.one"), first, true, true);
        fixture_plugin("acme.two", &widget_manifest("acme.two"), second, true, true);

        let bundle = export().unwrap();
        assert_eq!(bundle.plugins.len(), 2, "{:?}", bundle.plugins);

        let parsed = CityHallBundle::from_toml(&bundle.to_toml().unwrap()).unwrap();
        let mut report = apply_base(&parsed).unwrap();
        apply_plugins(
            &parsed.plugins,
            PluginApproval::Publisher,
            &mut report,
            &crate::plugin::install::OperationLog::Inherit,
        )
        .await;
        assert!(
            report.plugins_installed.is_empty(),
            "{:?}",
            report.plugins_installed
        );
        assert_eq!(report.preserved.len(), 2, "{:?}", report.preserved);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plugins_from_one_repo_install_in_either_bundle_order() {
        let _home = crate::session::test_support::isolate_app_dir();
        // A local bare repo stands in for gh:acme/widget, so the test never touches the network.
        let base = tempfile::tempdir().unwrap();
        let work = base.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let run_git = crate::git::test_support::run_git;
        run_git(&work, &["init", "-q", "-b", "main"]);
        run_git(&work, &["config", "user.email", "t@t.test"]);
        run_git(&work, &["config", "user.name", "Test"]);
        std::fs::write(
            work.join("aoe-plugin.toml"),
            "id = \"acme.one\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "-q", "-m", "first"]);
        let sha1 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
        let bare = base.path().join("acme").join("widget.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run_git(
            base.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        std::fs::write(
            work.join("aoe-plugin.toml"),
            "id = \"acme.two\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "-q", "-m", "second"]);
        let sha2 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
        run_git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

        let clone_base = format!("file://{}", base.path().display());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ])
        .and_unset(&["AOE_FEATURED_INDEX_PATH"]);

        let first_source = format!("gh:acme/widget@{}", sha1);
        let second_source = format!("gh:acme/widget@{}", sha2);

        // Forward order on a fresh app dir installs both plugins.
        {
            let _home = crate::session::test_support::isolate_app_dir();
            let bundle = CityHallBundle {
                schema_version: PLUGINS_SCHEMA_VERSION,
                plugins: vec![first_source.clone(), second_source.clone()]
                    .into_iter()
                    .map(|source| BundlePlugin { source })
                    .collect(),
                ..Default::default()
            };
            let mut report = ApplyReport::default();
            apply_plugins(
                &bundle.plugins,
                PluginApproval::Publisher,
                &mut report,
                &crate::plugin::install::OperationLog::Inherit,
            )
            .await;
            assert!(
                report.plugins_installed.contains(&"acme.one".to_string()),
                "{:?}",
                report
            );
            assert!(
                report.plugins_installed.contains(&"acme.two".to_string()),
                "{:?}",
                report
            );
            assert!(report.failures.is_empty(), "{:?}", report.failures);
        }

        // Preinstalled case on the same app dir: install the first plugin, then apply a bundle
        // listing the second followed by the first. The second must install while the first is
        // preserved; without repo_counts the second is refused as a changed pin.
        {
            let _home = crate::session::test_support::isolate_app_dir();
            let bundle = CityHallBundle {
                schema_version: PLUGINS_SCHEMA_VERSION,
                plugins: vec![BundlePlugin {
                    source: first_source.clone(),
                }],
                ..Default::default()
            };
            let mut report = ApplyReport::default();
            apply_plugins(
                &bundle.plugins,
                PluginApproval::Publisher,
                &mut report,
                &crate::plugin::install::OperationLog::Inherit,
            )
            .await;
            assert!(
                report.plugins_installed.contains(&"acme.one".to_string()),
                "{:?}",
                report
            );
            assert!(report.failures.is_empty(), "{:?}", report.failures);

            let bundle = CityHallBundle {
                schema_version: PLUGINS_SCHEMA_VERSION,
                plugins: vec![second_source.clone(), first_source.clone()]
                    .into_iter()
                    .map(|source| BundlePlugin { source })
                    .collect(),
                ..Default::default()
            };
            let mut report = ApplyReport::default();
            apply_plugins(
                &bundle.plugins,
                PluginApproval::Publisher,
                &mut report,
                &crate::plugin::install::OperationLog::Inherit,
            )
            .await;
            assert!(
                report.plugins_installed.contains(&"acme.two".to_string()),
                "{:?}",
                report
            );
            assert!(
                report.preserved.iter().any(|s| s == &first_source),
                "{:?}",
                report
            );
            assert!(report.failures.is_empty(), "{:?}", report.failures);
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_exact_eligible_installation_wins_over_a_different_pin() {
        let _home = crate::session::test_support::isolate_app_dir();
        let old = "gh:acme/widget@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let wanted = "gh:acme/widget@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        fixture_plugin("acme.old", &widget_manifest("acme.old"), old, true, true);
        fixture_plugin(
            "acme.widget",
            &widget_manifest("acme.widget"),
            wanted,
            true,
            true,
        );
        assert!(matches!(
            installed_plugin(wanted),
            InstalledPlugin::Same(source) if source == wanted
        ));
        let unpinned = "gh:acme/widget";
        assert!(matches!(
            installed_plugin(unpinned),
            InstalledPlugin::Same(source) if source == unpinned
        ));
    }

    #[test]
    fn same_source_and_same_reference_cover_their_cases() {
        let cases = [
            (
                "gh:Acme/Widget@0123456789ABCDEF0123456789ABCDEF01234567",
                "gh:acme/widget@0123456789abcdef0123456789abcdef01234567",
                true,
            ),
            ("gh:acme/widget@v1.0.0", "gh:acme/widget@v1.0.0", true),
            ("gh:acme/widget@v1.0.0", "gh:acme/widget@V1.0.0", false),
            ("gh:acme/widget", "gh:acme/widget@abc", false),
            ("gh:acme/widget@abc", "gh:acme/widget", false),
            ("gh:acme/a", "gh:acme/b", false),
            ("not-a-source", "not-a-source", true),
            ("not-a-source", "other", false),
        ];
        for (a, b, expected) in cases {
            assert_eq!(same_source(a, b), expected, "{a} vs {b}");
        }
        // same_reference directly
        assert!(same_reference(None, None));
        assert!(!same_reference(Some("abc"), None));
        assert!(same_reference(
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some("0123456789ABCDEF0123456789ABCDEF01234567")
        ));
        assert!(!same_reference(
            Some("0123456789abcdef0123456789abcdef01234567"),
            Some("0123456789abcdef0123456789abcdef01234568")
        ));
        assert!(same_reference(Some("v1.0.0"), Some("v1.0.0")));
        assert!(!same_reference(Some("v1.0.0"), Some("v1.0.1")));
    }

    #[test]
    #[serial_test::serial]
    fn an_ineligible_installation_is_not_preserved() {
        let _home = crate::session::test_support::isolate_app_dir();
        let source = "gh:acme/widget@0123456789abcdef0123456789abcdef01234567";
        fixture_plugin(
            "acme.widget",
            "id = \"acme.widget\"\nname = \"Incompatible\"\nversion = \"1.0.0\"\napi_version = 2\naoe_version = \">=999\"\n",
            source,
            true,
            true,
        );
        assert!(matches!(installed_plugin(source), InstalledPlugin::None));
    }

    #[test]
    #[serial_test::serial]
    fn recovery_uses_the_colliding_id_not_a_sibling_from_the_same_repo() {
        let _home = crate::session::test_support::isolate_app_dir();
        let first = "gh:acme/widget@aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let second = "gh:acme/widget@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        fixture_plugin("acme.one", &widget_manifest("acme.one"), first, true, true);
        fixture_plugin("acme.two", &widget_manifest("acme.two"), second, true, true);

        let wanted = "gh:acme/widget@cccccccccccccccccccccccccccccccccccccccc";
        // The colliding id is acme.two; recovery should name it, not acme.one.
        let recovered = installed_plugin_for(wanted, "acme.two");
        match recovered {
            InstalledPlugin::DifferentPin { id, .. } => {
                assert_eq!(id, "acme.two");
            }
            other => panic!("expected a changed pin for acme.two, got {other:?}"),
        }
        // An unknown colliding id withholds uninstall advice.
        assert!(matches!(
            installed_plugin_for(wanted, "acme.missing"),
            InstalledPlugin::None
        ));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_changed_pin_reports_an_update_failure_after_identifying_the_candidate() {
        let cases = [
            (PluginApproval::Publisher, false),
            (PluginApproval::Interactive, true),
        ];
        for (approval, interactive) in cases {
            let _home = crate::session::test_support::isolate_app_dir();
            let base = tempfile::tempdir().unwrap();
            let run_git = crate::git::test_support::run_git;
            let work = base.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            run_git(&work, &["init", "-q", "-b", "main"]);
            run_git(&work, &["config", "user.email", "t@t.test"]);
            run_git(&work, &["config", "user.name", "Test"]);
            std::fs::write(
                work.join("aoe-plugin.toml"),
                "id = \"acme.widget\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
            )
            .unwrap();
            run_git(&work, &["add", "."]);
            run_git(&work, &["commit", "-q", "-m", "first"]);
            let sha1 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
            std::fs::write(
                work.join("aoe-plugin.toml"),
                "id = \"acme.widget\"\nname = \"Widget\"\nversion = \"1.0.1\"\napi_version = 2\n",
            )
            .unwrap();
            run_git(&work, &["add", "."]);
            run_git(&work, &["commit", "-q", "-m", "second"]);
            let sha2 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
            let bare = base.path().join("acme").join("widget.git");
            std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
            run_git(
                base.path(),
                &[
                    "clone",
                    "-q",
                    "--bare",
                    work.to_str().unwrap(),
                    bare.to_str().unwrap(),
                ],
            );
            run_git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

            let clone_base = format!("file://{}", base.path().display());
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ])
            .and_unset(&["AOE_FEATURED_INDEX_PATH"]);

            let installed = format!("gh:acme/widget@{sha1}");
            let wanted = format!("gh:acme/widget@{sha2}");
            let path = super::super::config::config_path().unwrap();
            let config = format!("[plugins.\"acme.widget\"]\nsource = \"{installed}\"\n");
            std::fs::write(&path, &config).unwrap();
            let dir = crate::plugin::plugins_dir().unwrap().join("acme.widget");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("aoe-plugin.toml"),
                "id = \"acme.widget\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
            )
            .unwrap();

            let bundle = CityHallBundle {
                schema_version: PLUGINS_SCHEMA_VERSION,
                plugins: vec![BundlePlugin {
                    source: wanted.clone(),
                }],
                ..Default::default()
            };
            let mut report = apply_base(&bundle).unwrap();
            apply_plugins(
                &bundle.plugins,
                approval,
                &mut report,
                &crate::plugin::install::OperationLog::Inherit,
            )
            .await;
            assert!(report.preserved.is_empty(), "{:?}", report.preserved);
            assert!(report.plugins_installed.is_empty());
            assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
            assert!(
                report.failures[0].contains("aoe plugin uninstall acme.widget"),
                "{:?}",
                report.failures
            );
            if interactive {
                assert!(
                    report.failures[0].contains("aoe plugin install"),
                    "{:?}",
                    report.failures
                );
            } else {
                assert!(
                    !report.failures[0].contains("aoe plugin update"),
                    "{:?}",
                    report.failures
                );
            }
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                config,
                "the installed plugin stays unchanged"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_one_entry_bundle_for_plugin_b_installs_beside_installed_plugin_a() {
        let _home = crate::session::test_support::isolate_app_dir();
        let base = tempfile::tempdir().unwrap();
        let run_git = crate::git::test_support::run_git;
        let work = base.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        run_git(&work, &["init", "-q", "-b", "main"]);
        run_git(&work, &["config", "user.email", "t@t.test"]);
        run_git(&work, &["config", "user.name", "Test"]);
        std::fs::write(
            work.join("aoe-plugin.toml"),
            "id = \"acme.one\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "-q", "-m", "first"]);
        let sha1 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
        std::fs::write(
            work.join("aoe-plugin.toml"),
            "id = \"acme.two\"\nname = \"Widget\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "-q", "-m", "second"]);
        let sha2 = run_git(&work, &["rev-parse", "HEAD"]).trim().to_string();
        let bare = base.path().join("acme").join("widget.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run_git(
            base.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        run_git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

        let clone_base = format!("file://{}", base.path().display());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ])
        .and_unset(&["AOE_FEATURED_INDEX_PATH"]);

        let installed_a = format!("gh:acme/widget@{sha1}");
        fixture_plugin(
            "acme.one",
            &widget_manifest("acme.one"),
            &installed_a,
            true,
            true,
        );
        let wanted_b = format!("gh:acme/widget@{sha2}");
        let bundle = CityHallBundle {
            schema_version: PLUGINS_SCHEMA_VERSION,
            plugins: vec![BundlePlugin {
                source: wanted_b.clone(),
            }],
            ..Default::default()
        };
        let mut report = apply_base(&bundle).unwrap();
        apply_plugins(
            &bundle.plugins,
            PluginApproval::Publisher,
            &mut report,
            &crate::plugin::install::OperationLog::Inherit,
        )
        .await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(
            report.plugins_installed.contains(&"acme.two".to_string()),
            "{:?}",
            report.plugins_installed
        );
        assert!(
            !report
                .failures
                .iter()
                .any(|f| f.contains("aoe plugin uninstall acme.one")),
            "{:?}",
            report.failures
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_non_featured_source_needs_a_full_commit_in_its_ref() {
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        assert!(plugin_source_refusal("gh:acme/widget").is_some());
        assert!(plugin_source_refusal("gh:acme/widget@v1.0.0").is_some());
        assert!(plugin_source_refusal("gh:acme").is_some());
        assert!(
            plugin_source_refusal("gh:acme/widget@0123456789abcdef0123456789abcdef01234567")
                .is_none()
        );
        assert!(plugin_source_refusal("gh:agent-of-empires/plugin-github").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_v3_bundle_reconciles_mcp_servers_only_when_the_section_is_present() {
        let _home = crate::session::test_support::isolate_app_dir();
        let path = mcp_json();
        apply_base(&mcp_bundle(vec![mcp("docs", "https://e/mcp", &[])])).unwrap();
        let provisioned = std::fs::read_to_string(&path).unwrap();

        let omitted = CityHallBundle {
            schema_version: PLUGINS_SCHEMA_VERSION,
            ..Default::default()
        };
        let report = apply_base(&omitted).unwrap();
        assert!(report.mcp_removed.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), provisioned);

        let explicit_empty = CityHallBundle {
            schema_version: PLUGINS_SCHEMA_VERSION,
            mcp_servers: Some(vec![]),
            ..Default::default()
        };
        let report = apply_base(&explicit_empty).unwrap();
        assert_eq!(report.mcp_removed, vec!["docs"]);
    }
}
