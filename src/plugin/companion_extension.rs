//! Companion extensions a plugin ships for its own agent.
//!
//! AoE owns only what it wrote: every install records the files it placed and
//! their content hash, so an update or an uninstall touches those files and
//! nothing else. A target AoE cannot prove it wrote is left untouched and the
//! install is refused before any file is written.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use aoe_plugin_api::agent_integration::AgentExtensionDeclaration;

const RECORD_SCHEMA_VERSION: u32 = 1;

/// The user's answer, recorded per plugin, tool and resolved config directory so
/// the offer is not repeated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Installed,
    Skipped,
}

/// What an answer leaves the extension as, on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The user asked for it and the recorded files are in place.
    Installed,
    /// The user asked not to install it.
    Skipped,
    /// The user asked for it, and the plugin now declares another version.
    UpdateAvailable,
}

/// One file the plugin ships and AoE would write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionFile {
    /// Plugin-relative source.
    pub source: String,
    /// Path under the agent's config directory.
    pub target: String,
}

/// A companion extension an active plugin offers one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    pub plugin_id: String,
    pub plugin_version: String,
    pub tool: String,
    pub display_name: String,
    /// Installed plugin directory the sources are read from.
    pub plugin_dir: PathBuf,
    /// Absolute host config directory the files are written under, with every
    /// symlink already resolved.
    pub config_dir: PathBuf,
    pub files: Vec<ExtensionFile>,
}

impl Extension {
    /// Absolute host path of one declared file.
    pub fn host_path(&self, target: &str) -> PathBuf {
        self.config_dir.join(target)
    }

    /// The extension one declaration describes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_declaration(
        plugin_id: &str,
        plugin_version: &str,
        tool: &str,
        display_name: &str,
        plugin_dir: &Path,
        declaration: &AgentExtensionDeclaration,
        home: &Path,
        config: &crate::session::Config,
        profile: &str,
    ) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            plugin_version: plugin_version.to_string(),
            tool: tool.to_string(),
            display_name: display_name.to_string(),
            plugin_dir: plugin_dir.to_path_buf(),
            config_dir: resolve_config_dir(declaration, tool, home, config, profile),
            files: declaration
                .files
                .iter()
                .map(|file| ExtensionFile {
                    source: file.source.clone(),
                    target: file.target.clone(),
                })
                .collect(),
        }
    }
}

/// The agent's config directory: the session's declared root wins, then the
/// environment override, then the declared path under the home directory.
fn resolve_config_dir(
    declaration: &AgentExtensionDeclaration,
    tool: &str,
    home: &Path,
    config: &crate::session::Config,
    profile: &str,
) -> PathBuf {
    if let Some(root) = config.session.agent_config_dir_for(tool, home) {
        return resolved_root(&root);
    }
    let host_env = host_environment(config, profile);
    if let Some(value) = declaration
        .config_dir_env_var
        .as_deref()
        .and_then(|var| crate::hooks::resolve_config_dir_override(var, &host_env))
        .map(PathBuf::from)
        .filter(|value| value.is_absolute())
    {
        return resolved_root(&value);
    }
    resolved_root(&home.join(&declaration.config_dir))
}

/// The Session's host environment, which its launch exports: the layer core
/// inherits for the profile, then the profile's own configured entries.
fn host_environment(config: &crate::session::Config, profile: &str) -> Vec<String> {
    let mut env: Vec<String> = crate::session::environment::inherited_host_env(profile)
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    env.extend(config.environment.iter().cloned());
    env
}

/// `dir` with every symlink resolved, so the write anchors on a real directory
/// rather than a link a process sharing the sandbox could swap. A directory that
/// does not exist yet is resolved through its nearest existing ancestor.
fn resolved_root(dir: &Path) -> PathBuf {
    if let Ok(canonical) = dir.canonicalize() {
        return canonical;
    }
    let mut existing = dir;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) {
        match existing.canonicalize() {
            Ok(canonical) => {
                let mut root = canonical;
                root.extend(tail.iter().rev());
                return root;
            }
            Err(_) => {
                tail.push(name.to_os_string());
                existing = parent;
            }
        }
    }
    dir.to_path_buf()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    schema_version: u32,
    plugin_id: String,
    /// The version the user last answered about. Files may hold an older
    /// version when the user declined an update.
    plugin_version: String,
    tool: String,
    /// Absolute directory the recorded files were written under, so an
    /// uninstall needs no manifest.
    config_dir: PathBuf,
    choice: Choice,
    /// False while a failed write left only part of the declaration in place.
    #[serde(default)]
    incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<RecordedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedFile {
    target: String,
    sha256: String,
}

impl Record {
    /// Whether the record names `target` in this exact directory, so only its
    /// bytes can tell whether AoE still owns it.
    fn covers(&self, config_dir: &Path, target: &str) -> bool {
        self.config_dir == config_dir && self.files.iter().any(|file| file.target == target)
    }

    /// Whether AoE wrote `target` in this exact directory and it still holds
    /// exactly what it wrote.
    fn owns(&self, config_dir: &Path, target: &str, contents: &[u8]) -> bool {
        self.config_dir == config_dir
            && self
                .files
                .iter()
                .any(|file| file.target == target && file.sha256 == digest(contents))
    }
}

/// A refusal caused by a target AoE does not own, reported as a conflict.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConflictRefusal(pub String);

/// Files whose targets AoE did not install, left exactly as found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Uninstall {
    pub removed: Vec<String>,
    pub kept: Vec<String>,
}

/// What one target holds, as far as AoE can prove.
enum Target {
    /// No entry at the path.
    Missing,
    /// A regular file with these bytes.
    Present(Vec<u8>),
    /// An entry AoE cannot read or verify: a symlink, a directory, or a file it
    /// cannot open.
    Unverifiable,
}

fn records_dir() -> Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("companion-extensions"))
}

fn record_path(plugin_id: &str, tool: &str, config_dir: &Path) -> Result<PathBuf> {
    let leaf: String = format!("{plugin_id}__{tool}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir_hash = digest(config_dir.to_string_lossy().as_bytes());
    Ok(records_dir()?.join(format!("{leaf}__{}.json", &dir_hash[..16])))
}

fn load_record(plugin_id: &str, tool: &str, config_dir: &Path) -> Result<Option<Record>> {
    let path = record_path(plugin_id, tool, config_dir)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_record(record: &Record) -> Result<()> {
    let path = record_path(&record.plugin_id, &record.tool, &record.config_dir)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(record)?)
        .with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("writing {}", path.display()))
}

fn delete_record(plugin_id: &str, tool: &str, config_dir: &Path) -> Result<()> {
    let path = record_path(plugin_id, tool, config_dir)?;
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Every record AoE wrote for one plugin.
fn records_for_plugin(plugin_id: &str) -> Result<Vec<Record>> {
    let dir = records_dir()?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_json::from_str::<Record>(&text) {
            Ok(record) if record.plugin_id == plugin_id => records.push(record),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: "plugin.extension", path = %path.display(), %error, "ignoring an unreadable companion extension record");
            }
        }
    }
    Ok(records)
}

/// The one extension an active plugin offers `tool`.
///
/// Two active plugins claiming the same tool make the offer ambiguous, so
/// neither is offered until one of them stops claiming it.
pub fn offer(tool: &str, config: &crate::session::Config, profile: &str) -> Option<Extension> {
    let home = dirs::home_dir()?;
    let registry = crate::plugin::registry();
    let mut offers: Vec<Extension> = registry
        .active()
        .filter_map(|plugin| {
            let dir = plugin.dir.as_deref()?;
            plugin
                .manifest
                .agent_integrations
                .iter()
                .filter(|integration| integration.tool == tool)
                .find_map(|integration| {
                    let declaration = integration.extension.as_ref()?;
                    Some(Extension::from_declaration(
                        plugin.id(),
                        &plugin.manifest.version,
                        tool,
                        integration.display_name.as_deref().unwrap_or(tool),
                        dir,
                        declaration,
                        &home,
                        config,
                        profile,
                    ))
                })
        })
        .collect();
    let ambiguous = offers.len() > 1;
    if ambiguous {
        tracing::warn!(
            target: "plugin.extension",
            tool,
            plugins = %offers.iter().map(|offer| offer.plugin_id.as_str()).collect::<Vec<_>>().join(", "),
            "two active plugins offer a companion extension for one tool; neither is offered"
        );
        return None;
    }
    offers.pop()
}

/// The extension's recorded answer, or `None` when the user has not answered.
///
/// Reads only: a version bump that ships the same bytes needs no new answer and
/// writes nothing, so a read never races an install or a removal.
pub fn decided(extension: &Extension) -> Result<Option<State>> {
    let Some(record) = load_record(&extension.plugin_id, &extension.tool, &extension.config_dir)?
    else {
        return Ok(None);
    };
    Ok(Some(match record.choice {
        Choice::Skipped => State::Skipped,
        Choice::Installed if record.incomplete => State::UpdateAvailable,
        Choice::Installed if record.plugin_version == extension.plugin_version => State::Installed,
        Choice::Installed if same_contents(&record, extension) => State::Installed,
        Choice::Installed => State::UpdateAvailable,
    }))
}

/// Whether the declaration ships exactly the bytes AoE recorded, in the same
/// directory, so a plugin version bump alone needs no answer.
fn same_contents(record: &Record, extension: &Extension) -> bool {
    record.config_dir == extension.config_dir
        && record.files.len() == extension.files.len()
        && extension.files.iter().all(|file| {
            let Ok(contents) = std::fs::read(extension.plugin_dir.join(&file.source)) else {
                return false;
            };
            record.files.iter().any(|recorded| {
                recorded.target == file.target && recorded.sha256 == digest(&contents)
            })
        })
}

/// Targets that already exist and that AoE did not install, or cannot verify.
pub fn external_files(extension: &Extension) -> Vec<String> {
    let record = load_record(&extension.plugin_id, &extension.tool, &extension.config_dir)
        .ok()
        .flatten();
    extension
        .files
        .iter()
        .filter_map(|file| {
            let path = extension.host_path(&file.target);
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                // An entry AoE cannot inspect is external whether or not it is a
                // file, so it is never read here.
                Err(_) => return Some(path.display().to_string()),
                Ok(_) => {}
            }
            // Only a recorded target can be AoE's, and only its bytes prove it
            // still is. An unrecorded entry is external without a read.
            let owned = record.as_ref().is_some_and(|record| {
                record.covers(&extension.config_dir, &file.target)
                    && matches!(
                        read_target(extension, &file.target),
                        Target::Present(bytes)
                            if record.owns(&extension.config_dir, &file.target, &bytes)
                    )
            });
            (!owned).then(|| path.display().to_string())
        })
        .collect()
}

/// The extension to ask about on first use, if any.
///
/// An extension the user already answered for is not asked about again, and one
/// whose files another tool owns is left alone rather than offered and refused.
pub fn pending_offer(
    tool: &str,
    config: &crate::session::Config,
    profile: &str,
    sandboxed: bool,
) -> Option<Extension> {
    let extension = offer(tool, config, profile)?;
    // ADR 0008: a sandboxed Session only receives the targets its mount seeds.
    if sandboxed && !sandbox_seeds_extension(&extension, &config.session) {
        return None;
    }
    match decided(&extension) {
        Ok(Some(State::Installed)) | Ok(Some(State::Skipped)) => None,
        // An update is offered only while AoE still owns every target file.
        Ok(Some(State::UpdateAvailable)) | Ok(None) if external_files(&extension).is_empty() => {
            Some(extension)
        }
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(target: "plugin.extension", %error, "could not read the companion extension record");
            None
        }
    }
}

/// Whether every resolved target lies under a path the sandbox mount seeds.
fn sandbox_seeds_extension(
    extension: &Extension,
    session: &crate::session::config::SessionConfig,
) -> bool {
    let Some((host_root, copy_files, copy_dirs)) =
        crate::session::config::container_config::sandbox_config_mount(&extension.tool, session)
    else {
        return false;
    };
    let root = resolved_root(&host_root);
    extension.files.iter().all(|file| {
        let path = extension.host_path(&file.target);
        let Ok(relative) = path.strip_prefix(&root) else {
            return false;
        };
        let relative = relative.to_string_lossy();
        copy_files.iter().any(|file| *file == relative)
            || copy_dirs
                .iter()
                .any(|dir| relative == *dir || relative.starts_with(&format!("{dir}/")))
    })
}

/// Write every declared file, then record them as AoE's.
///
/// One target AoE cannot prove it wrote refuses the whole install before any
/// file is written, so a refusal never leaves a half-written extension or an
/// overwritten user file.
pub fn install(extension: &Extension) -> Result<()> {
    // Plugin install, update and removal hold this lock, so an acceptance cannot
    // race its plugin's removal.
    let _operation = crate::plugin::install::begin_operation()?;
    verify_installed_instance(extension)?;

    let old = load_record(&extension.plugin_id, &extension.tool, &extension.config_dir)?
        .filter(|record| record.config_dir == extension.config_dir);
    let in_place = old.as_ref();

    let mut planned = Vec::with_capacity(extension.files.len());
    for file in &extension.files {
        let source = extension.plugin_dir.join(&file.source);
        let contents = std::fs::read(&source)
            .with_context(|| format!("reading {} from the plugin", source.display()))?;
        let target = read_target(extension, &file.target);
        let owned = in_place.is_some_and(|record| match &target {
            Target::Present(bytes) => record.owns(&extension.config_dir, &file.target, bytes),
            Target::Missing | Target::Unverifiable => false,
        });
        match target {
            Target::Missing => {}
            Target::Present(_) if owned => {}
            Target::Present(_) => {
                return Err(ConflictRefusal(format!(
                    "{} already exists and AoE did not install it; AoE left it untouched. Move it away, or remove the extension, and try again",
                    extension.host_path(&file.target).display()
                ))
                .into())
            }
            Target::Unverifiable => {
                return Err(ConflictRefusal(format!(
                    "{} exists and AoE cannot tell whether it installed it; AoE left it untouched",
                    extension.host_path(&file.target).display()
                ))
                .into())
            }
        }
        planned.push((file, contents));
    }

    // Retire the targets the previous declaration owned and this one drops.
    // Refusals above run before this, so a refused update keeps the old files.
    if let Some(old) = &old {
        for file in &old.files {
            if extension
                .files
                .iter()
                .any(|planned| planned.target == file.target)
            {
                continue;
            }
            crate::session::remove_file_no_follow_if(
                &old.config_dir,
                Path::new(&file.target),
                |bytes| digest(bytes) == file.sha256,
            )
            .with_context(|| format!("removing {}", old.config_dir.join(&file.target).display()))?;
        }
    }

    let mut written: Vec<RecordedFile> = Vec::with_capacity(planned.len());
    for (file, contents) in &planned {
        if let Err(error) = crate::session::replace_file_no_follow(
            &extension.config_dir,
            Path::new(&file.target),
            contents,
        ) {
            // Keep every file that is still AoE's owned: what already landed and
            // the previous versions of the targets not yet replaced.
            let mut kept = written.clone();
            if let Some(old) = in_place {
                for file in &old.files {
                    if planned
                        .iter()
                        .any(|(planned, _)| planned.target == file.target)
                        && !written.iter().any(|written| written.target == file.target)
                    {
                        kept.push(file.clone());
                    }
                }
            }
            if !kept.is_empty() {
                let mut record = record_for(extension, Choice::Installed, kept);
                record.incomplete = true;
                save_record(&record)?;
            }
            return Err(error).with_context(|| {
                format!("writing {}", extension.host_path(&file.target).display())
            });
        }
        written.push(RecordedFile {
            target: file.target.clone(),
            sha256: digest(contents),
        });
    }

    save_record(&record_for(extension, Choice::Installed, written))
}

fn record_for(extension: &Extension, choice: Choice, files: Vec<RecordedFile>) -> Record {
    Record {
        schema_version: RECORD_SCHEMA_VERSION,
        plugin_id: extension.plugin_id.clone(),
        plugin_version: extension.plugin_version.clone(),
        tool: extension.tool.clone(),
        config_dir: extension.config_dir.clone(),
        choice,
        incomplete: false,
        files,
    }
}

/// Refuse an acceptance that no longer names the installed plugin, because the
/// plugin may have been updated, disabled or removed while the offer was open.
fn verify_installed_instance(extension: &Extension) -> Result<()> {
    let manifest_path = extension.plugin_dir.join("aoe-plugin.toml");
    let text = std::fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "reading {}; the companion extension was not installed",
            manifest_path.display()
        )
    })?;
    let manifest = aoe_plugin_api::PluginManifest::from_toml_str(&text).with_context(|| {
        format!(
            "parsing {}; the companion extension was not installed",
            manifest_path.display()
        )
    })?;
    if manifest.id.as_str() != extension.plugin_id || manifest.version != extension.plugin_version {
        bail!(
            "the plugin {} is now {}, not {}; open a new Session to review its companion extension",
            extension.plugin_id,
            manifest.version,
            extension.plugin_version
        );
    }
    let declared = manifest
        .agent_integrations
        .iter()
        .filter(|integration| integration.tool == extension.tool)
        .find_map(|integration| integration.extension.as_ref())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the plugin {} no longer declares a companion extension for {}; nothing was installed",
                extension.plugin_id,
                extension.tool
            )
        })?;
    let mut declared: Vec<(String, String)> = declared
        .files
        .iter()
        .map(|file| (file.source.clone(), file.target.clone()))
        .collect();
    let mut offered: Vec<(String, String)> = extension
        .files
        .iter()
        .map(|file| (file.source.clone(), file.target.clone()))
        .collect();
    declared.sort();
    offered.sort();
    if declared != offered {
        bail!(
            "the plugin {} changed the files of its companion extension; open a new Session to review them",
            extension.plugin_id
        );
    }
    Ok(())
}

/// Record that the user does not want this extension, so the offer is not
/// repeated for this plugin and tool.
///
/// Declining an update keeps the files AoE installed, the directory it wrote
/// them in, and its ownership of them; only the answered version moves.
pub fn skip(extension: &Extension) -> Result<()> {
    // Serialize the record read and write with plugin install, update and removal.
    let _operation = crate::plugin::install::begin_operation()?;
    if let Some(mut record) =
        load_record(&extension.plugin_id, &extension.tool, &extension.config_dir)?
            .filter(|record| record.choice == Choice::Installed && !record.files.is_empty())
    {
        record.plugin_version = extension.plugin_version.clone();
        return save_record(&record);
    }
    save_record(&record_for(extension, Choice::Skipped, Vec::new()))
}

/// Remove the files AoE installed and still owns.
///
/// A file whose contents no longer match the record belongs to whoever changed
/// it, so it stays and the record is dropped: the extension is no longer AoE's.
pub fn uninstall(extension: &Extension) -> Result<Uninstall> {
    let Some(record) = load_record(&extension.plugin_id, &extension.tool, &extension.config_dir)?
    else {
        return Ok(Uninstall::default());
    };
    let outcome = remove_recorded(&record)?;
    delete_record(&extension.plugin_id, &extension.tool, &extension.config_dir)?;
    Ok(outcome)
}

/// Remove one plugin's extensions. Reads only the records, so it works after
/// the plugin tree is gone.
pub fn uninstall_plugin(plugin_id: &str) -> Result<Uninstall> {
    let mut outcome = Uninstall::default();
    for record in records_for_plugin(plugin_id)? {
        let removed = remove_recorded(&record)?;
        outcome.removed.extend(removed.removed);
        outcome.kept.extend(removed.kept);
        delete_record(&record.plugin_id, &record.tool, &record.config_dir)?;
    }
    Ok(outcome)
}

fn remove_recorded(record: &Record) -> Result<Uninstall> {
    let mut outcome = Uninstall::default();
    for file in &record.files {
        let path = record.config_dir.join(&file.target);
        let removed = crate::session::remove_file_no_follow_if(
            &record.config_dir,
            Path::new(&file.target),
            |bytes| digest(bytes) == file.sha256,
        )
        .with_context(|| format!("removing {}", path.display()))?;
        if removed {
            outcome.removed.push(path.display().to_string());
        } else if std::fs::symlink_metadata(&path).is_ok() {
            outcome.kept.push(path.display().to_string());
        }
    }
    Ok(outcome)
}

fn read_target(extension: &Extension, target: &str) -> Target {
    let path = extension.host_path(target);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Target::Missing,
        Err(_) => Target::Unverifiable,
        Ok(metadata) if !metadata.is_file() => Target::Unverifiable,
        Ok(_) => match crate::session::read_file_no_follow_bytes(
            &extension.config_dir,
            Path::new(target),
        ) {
            Ok(Some(bytes)) => Target::Present(bytes),
            _ => Target::Unverifiable,
        },
    }
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::{isolate_app_dir_at, AppDirGuard};

    const SOURCE: &str = "extension/status.js";
    const FIRST: &str = "extensions/aoe-status.js";
    const SECOND: &str = "config/aoe.json";

    struct Fixture {
        temp: tempfile::TempDir,
        _app: AppDirGuard,
        plugin_dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::TempDir::new().unwrap();
        let app = isolate_app_dir_at(temp.path());
        let plugin_dir = temp.path().join("plugins/acme.omp");
        std::fs::create_dir_all(plugin_dir.join("extension")).unwrap();
        std::fs::write(plugin_dir.join(SOURCE), "v1").unwrap();
        Fixture {
            temp,
            _app: app,
            plugin_dir,
        }
    }

    impl Fixture {
        fn extension(&self, version: &str) -> Extension {
            self.extension_with(version, &[FIRST, SECOND])
        }

        fn extension_with(&self, version: &str, targets: &[&str]) -> Extension {
            self.publish_manifest(version, targets);
            Extension {
                plugin_id: "acme.omp".to_string(),
                plugin_version: version.to_string(),
                tool: "omp".to_string(),
                display_name: "OMP".to_string(),
                plugin_dir: self.plugin_dir.clone(),
                config_dir: self.temp.path().join(".omp/agent"),
                files: targets
                    .iter()
                    .map(|target| ExtensionFile {
                        source: SOURCE.to_string(),
                        target: target.to_string(),
                    })
                    .collect(),
            }
        }

        /// The installed manifest the acceptance is checked against.
        fn publish_manifest(&self, version: &str, targets: &[&str]) {
            let files = targets
                .iter()
                .map(|target| {
                    format!("[[agent_integrations.extension.files]]\nsource = \"{SOURCE}\"\ntarget = \"{target}\"\n")
                })
                .collect::<String>();
            let manifest = format!(
                "id = \"acme.omp\"\nname = \"Acme\"\nversion = \"{version}\"\napi_version = 46\n\n\
                 [[agent_integrations]]\ntool = \"omp\"\ncommand = \"omp\"\n\n\
                 [agent_integrations.extension]\nconfig_dir = \".omp/agent\"\n{files}"
            );
            std::fs::write(self.plugin_dir.join("aoe-plugin.toml"), manifest).unwrap();
        }

        fn content(&self, extension: &Extension, target: &str) -> String {
            std::fs::read_to_string(extension.host_path(target)).unwrap()
        }

        fn publish(&self, body: &str) {
            std::fs::write(self.plugin_dir.join(SOURCE), body).unwrap();
        }
    }

    #[test]
    #[serial_test::serial]
    fn install_writes_the_declared_files_and_records_them() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");

        install(&extension).unwrap();

        assert_eq!(fixture.content(&extension, FIRST), "v1");
        assert_eq!(fixture.content(&extension, SECOND), "v1");
        assert_eq!(decided(&extension).unwrap(), Some(State::Installed));
        assert!(external_files(&extension).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn install_refuses_a_file_it_did_not_write_and_writes_nothing_else() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");
        std::fs::create_dir_all(extension.host_path(FIRST).parent().unwrap()).unwrap();
        std::fs::write(extension.host_path(FIRST), "mine").unwrap();

        let error = install(&extension).unwrap_err().to_string();

        assert!(error.contains("left it untouched"), "{error}");
        assert_eq!(fixture.content(&extension, FIRST), "mine");
        assert!(
            !extension.host_path(SECOND).exists(),
            "a refused install must not write its other targets"
        );
        assert_eq!(decided(&extension).unwrap(), None);
        assert_eq!(
            external_files(&extension),
            vec![extension.host_path(FIRST).display().to_string()]
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_refuses_a_symlink_it_cannot_verify() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");
        let outside = fixture.temp.path().join("outside.js");
        std::fs::write(&outside, "not AoE's").unwrap();
        std::fs::create_dir_all(extension.host_path(FIRST).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, extension.host_path(FIRST)).unwrap();

        let error = install(&extension).unwrap_err().to_string();

        assert!(error.contains("left it untouched"), "{error}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "not AoE's");
        assert!(
            std::fs::symlink_metadata(extension.host_path(FIRST))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is left as found"
        );
        assert_eq!(
            external_files(&extension),
            vec![extension.host_path(FIRST).display().to_string()]
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_update_replaces_what_aoe_wrote_and_stops_at_a_users_edit() {
        let fixture = fixture();
        let first = fixture.extension("1.0.0");
        install(&first).unwrap();

        fixture.publish("v2");
        let second = fixture.extension("2.0.0");
        assert_eq!(
            decided(&second).unwrap(),
            Some(State::UpdateAvailable),
            "a new plugin version offers an update"
        );
        install(&second).unwrap();
        assert_eq!(fixture.content(&second, FIRST), "v2");
        assert_eq!(decided(&second).unwrap(), Some(State::Installed));

        std::fs::write(second.host_path(SECOND), "mine").unwrap();
        fixture.publish("v3");
        let third = fixture.extension("3.0.0");
        let error = install(&third).unwrap_err().to_string();
        assert!(error.contains("left it untouched"), "{error}");
        assert_eq!(fixture.content(&third, SECOND), "mine");
        assert_eq!(
            fixture.content(&third, FIRST),
            "v2",
            "a conflict at the second target must leave the first exactly as it was"
        );
        assert_eq!(
            decided(&third).unwrap(),
            Some(State::UpdateAvailable),
            "the recorded version still answers for the installed files"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_update_retires_a_target_the_new_declaration_omits() {
        let fixture = fixture();
        install(&fixture.extension("1.0.0")).unwrap();

        let renamed = fixture.extension_with("2.0.0", &[FIRST]);
        install(&renamed).unwrap();

        assert!(renamed.host_path(FIRST).exists());
        assert!(
            !renamed.host_path(SECOND).exists(),
            "a target the declaration dropped is removed, so removal knows every file"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_acceptance_for_a_plugin_that_changed_is_refused() {
        let fixture = fixture();
        let offered = fixture.extension("1.0.0");
        fixture.publish_manifest("2.0.0", &[FIRST, SECOND]);

        let error = install(&offered).unwrap_err().to_string();

        assert!(error.contains("open a new Session"), "{error}");
        assert!(!offered.host_path(FIRST).exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_version_bump_with_the_same_files_needs_no_answer_and_writes_nothing() {
        let fixture = fixture();
        install(&fixture.extension("1.0.0")).unwrap();

        let bumped = fixture.extension("2.0.0");

        assert_eq!(
            decided(&bumped).unwrap(),
            Some(State::Installed),
            "identical bytes are not an update to offer"
        );
        assert_eq!(
            decided(&bumped).unwrap(),
            Some(State::Installed),
            "the answer stays the same on every read"
        );
        assert_eq!(
            load_record("acme.omp", "omp", &bumped.config_dir)
                .unwrap()
                .unwrap()
                .plugin_version,
            "1.0.0",
            "a read never moves the recorded version"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_decision_reads_while_a_plugin_operation_holds_the_lock() {
        let fixture = fixture();
        install(&fixture.extension("1.0.0")).unwrap();
        let bumped = fixture.extension("2.0.0");

        let operation = crate::plugin::install::begin_operation().unwrap();
        assert_eq!(
            decided(&bumped).unwrap(),
            Some(State::Installed),
            "a read does not wait on the plugin operation lock"
        );
        assert_eq!(
            load_record("acme.omp", "omp", &bumped.config_dir)
                .unwrap()
                .unwrap()
                .plugin_version,
            "1.0.0",
            "the read leaves the record as it was"
        );
        drop(operation);
    }

    #[test]
    #[serial_test::serial]
    fn uninstall_removes_only_the_files_aoe_still_owns() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");
        install(&extension).unwrap();
        std::fs::write(extension.host_path(SECOND), "mine").unwrap();

        let outcome = uninstall(&extension).unwrap();

        assert_eq!(
            outcome.removed,
            vec![extension.host_path(FIRST).display().to_string()]
        );
        assert_eq!(
            outcome.kept,
            vec![extension.host_path(SECOND).display().to_string()]
        );
        assert!(!extension.host_path(FIRST).exists());
        assert_eq!(fixture.content(&extension, SECOND), "mine");
        assert_eq!(decided(&extension).unwrap(), None, "the record is gone");
    }

    #[test]
    #[serial_test::serial]
    fn declining_an_update_keeps_aoe_ownership_of_the_installed_files() {
        let fixture = fixture();
        let first = fixture.extension("1.0.0");
        install(&first).unwrap();
        fixture.publish("v2");
        let second = fixture.extension("2.0.0");

        skip(&second).unwrap();

        assert_eq!(decided(&second).unwrap(), Some(State::Installed));
        assert_eq!(fixture.content(&second, FIRST), "v1");
        assert!(
            external_files(&second).is_empty(),
            "declining an update must not hand the files to the user"
        );
        let outcome = uninstall(&second).unwrap();
        assert_eq!(outcome.removed.len(), 2, "{outcome:?}");
        assert!(!second.host_path(FIRST).exists());
    }

    #[test]
    #[serial_test::serial]
    fn declining_an_update_keeps_the_directory_aoe_wrote_into() {
        let fixture = fixture();
        let installed = fixture.extension("1.0.0");
        install(&installed).unwrap();
        fixture.publish("v2");
        let moved = fixture.extension("2.0.0");
        let moved = Extension {
            config_dir: fixture.temp.path().join(".omp/other"),
            ..moved
        };

        skip(&moved).unwrap();

        assert_eq!(
            decided(&moved).unwrap(),
            Some(State::Skipped),
            "the declined offer at the new directory is not asked again"
        );
        assert_eq!(
            decided(&installed).unwrap(),
            Some(State::Installed),
            "the old directory keeps its own installed answer"
        );
        let outcome = uninstall_plugin("acme.omp").unwrap();
        assert_eq!(outcome.removed.len(), 2, "{outcome:?}");
        assert!(!installed.host_path(FIRST).exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_moved_config_directory_is_asked_about_again() {
        let fixture = fixture();
        let installed = fixture.extension("1.0.0");
        install(&installed).unwrap();

        let moved = Extension {
            config_dir: fixture.temp.path().join(".omp/other"),
            ..fixture.extension("1.0.0")
        };

        assert_eq!(
            decided(&moved).unwrap(),
            None,
            "the recorded answer covers the old directory, not this one"
        );
        assert_eq!(decided(&installed).unwrap(), Some(State::Installed));
    }

    #[test]
    #[serial_test::serial]
    fn accepting_in_one_directory_leaves_files_in_another_directory_alone() {
        let fixture = fixture();
        let first = fixture.extension("1.0.0");
        install(&first).unwrap();
        let other = Extension {
            config_dir: fixture.temp.path().join(".omp/other"),
            ..fixture.extension("1.0.0")
        };

        install(&other).unwrap();

        assert_eq!(decided(&first).unwrap(), Some(State::Installed));
        assert_eq!(decided(&other).unwrap(), Some(State::Installed));
        assert_eq!(fixture.content(&first, FIRST), "v1");
        assert_eq!(fixture.content(&other, FIRST), "v1");
        let outcome = uninstall(&other).unwrap();
        assert_eq!(outcome.removed.len(), 2, "{outcome:?}");
        assert!(!other.host_path(FIRST).exists());
        assert!(
            first.host_path(FIRST).exists(),
            "the other directory's files stay"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_refused_update_that_moves_the_directory_keeps_the_old_files() {
        let fixture = fixture();
        let installed = fixture.extension("1.0.0");
        install(&installed).unwrap();
        let moved = Extension {
            config_dir: fixture.temp.path().join(".omp/other"),
            ..fixture.extension("2.0.0")
        };
        let conflict = moved.host_path(FIRST);
        std::fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        std::fs::write(&conflict, "mine").unwrap();

        let error = install(&moved).unwrap_err().to_string();

        assert!(error.contains("left it untouched"), "{error}");
        assert_eq!(fixture.content(&installed, FIRST), "v1");
        assert_eq!(fixture.content(&installed, SECOND), "v1");
        assert_eq!(std::fs::read_to_string(&conflict).unwrap(), "mine");
    }

    #[test]
    #[serial_test::serial]
    fn a_skipped_offer_is_recorded_and_not_offered_again() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");

        skip(&extension).unwrap();

        assert_eq!(decided(&extension).unwrap(), Some(State::Skipped));
        assert!(
            !extension.host_path(FIRST).exists(),
            "skipping installs nothing"
        );
    }

    #[test]
    #[serial_test::serial]
    fn uninstalling_the_plugin_removes_its_extension_without_the_manifest() {
        let fixture = fixture();
        let extension = fixture.extension("1.0.0");
        install(&extension).unwrap();
        std::fs::remove_dir_all(&fixture.plugin_dir).unwrap();

        let outcome = uninstall_plugin("acme.omp").unwrap();

        assert_eq!(outcome.removed.len(), 2, "{outcome:?}");
        assert!(!extension.host_path(FIRST).exists());
        assert!(!extension.host_path(SECOND).exists());
    }
}
