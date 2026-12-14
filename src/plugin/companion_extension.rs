//! Companion extensions a plugin ships for its own agent.
//!
//! AoE owns only what it wrote: every install records the files it placed and
//! their content hash, so an update or an uninstall touches those files and
//! nothing else. A target AoE did not install is left untouched and the install
//! is refused before any file is written.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use aoe_plugin_api::agent_integration::AgentExtensionDeclaration;

const RECORD_SCHEMA_VERSION: u32 = 1;

/// The user's answer, recorded per plugin and tool so the offer is not repeated.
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
    /// Absolute host config directory the files are written under.
    pub config_dir: PathBuf,
    pub files: Vec<ExtensionFile>,
}

impl Extension {
    /// Absolute host path of one declared file.
    pub fn host_path(&self, target: &str) -> PathBuf {
        self.config_dir.join(target)
    }

    /// The extension one declaration describes, or `None` when the host has no
    /// home directory to place it in.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_declaration(
        plugin_id: &str,
        plugin_version: &str,
        tool: &str,
        display_name: &str,
        plugin_dir: &Path,
        declaration: &AgentExtensionDeclaration,
        home: &Path,
        session: &crate::session::config::SessionConfig,
    ) -> Self {
        Self {
            plugin_id: plugin_id.to_string(),
            plugin_version: plugin_version.to_string(),
            tool: tool.to_string(),
            display_name: display_name.to_string(),
            plugin_dir: plugin_dir.to_path_buf(),
            config_dir: resolve_config_dir(declaration, tool, home, session),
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
    session: &crate::session::config::SessionConfig,
) -> PathBuf {
    if let Some(root) = session.agent_config_dir_for(tool, home) {
        return root;
    }
    if let Some(value) = declaration
        .config_dir_env_var
        .as_deref()
        .and_then(std::env::var_os)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|value| value.is_absolute())
    {
        return value;
    }
    home.join(&declaration.config_dir)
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<RecordedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedFile {
    target: String,
    sha256: String,
}

impl Record {
    /// Whether AoE wrote `target` and it still holds exactly what it wrote.
    fn owns(&self, target: &str, contents: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.target == target && file.sha256 == digest(contents.as_bytes()))
    }
}

/// Files whose targets AoE did not install, left exactly as found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Uninstall {
    pub removed: Vec<String>,
    pub kept: Vec<String>,
}

fn records_dir() -> Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("companion-extensions"))
}

fn record_path(plugin_id: &str, tool: &str) -> Result<PathBuf> {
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
    Ok(records_dir()?.join(format!("{leaf}.json")))
}

fn load_record(plugin_id: &str, tool: &str) -> Result<Option<Record>> {
    let path = record_path(plugin_id, tool)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_record(record: &Record) -> Result<()> {
    let path = record_path(&record.plugin_id, &record.tool)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(record)?)
        .with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("writing {}", path.display()))
}

fn delete_record(plugin_id: &str, tool: &str) -> Result<()> {
    let path = record_path(plugin_id, tool)?;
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
pub fn offer(tool: &str, config: &crate::session::Config) -> Option<Extension> {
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
                        &config.session,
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
pub fn decided(extension: &Extension) -> Result<Option<State>> {
    let Some(record) = load_record(&extension.plugin_id, &extension.tool)? else {
        return Ok(None);
    };
    Ok(Some(match record.choice {
        Choice::Skipped => State::Skipped,
        Choice::Installed if record.plugin_version == extension.plugin_version => State::Installed,
        Choice::Installed => State::UpdateAvailable,
    }))
}

/// Targets that already exist and that AoE did not install.
pub fn external_files(extension: &Extension) -> Vec<String> {
    let record = load_record(&extension.plugin_id, &extension.tool)
        .ok()
        .flatten();
    extension
        .files
        .iter()
        .filter_map(|file| {
            let current = read_target(extension, &file.target).ok().flatten()?;
            let owned = record
                .as_ref()
                .is_some_and(|record| record.owns(&file.target, &current));
            (!owned).then(|| extension.host_path(&file.target).display().to_string())
        })
        .collect()
}

/// The extension to ask about on first use, if any.
///
/// An extension the user already answered for is not asked about again, and one
/// whose files another tool owns is left alone rather than offered and refused.
pub fn pending_offer(tool: &str, config: &crate::session::Config) -> Option<Extension> {
    let extension = offer(tool, config)?;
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

/// Write every declared file, then record them as AoE's.
///
/// One target AoE did not install refuses the whole install, so a refusal never
/// leaves a half-written extension or an overwritten user file.
pub fn install(extension: &Extension) -> Result<()> {
    let record = load_record(&extension.plugin_id, &extension.tool)?;
    let mut planned = Vec::with_capacity(extension.files.len());
    for file in &extension.files {
        let source = extension.plugin_dir.join(&file.source);
        let contents = std::fs::read(&source)
            .with_context(|| format!("reading {} from the plugin", source.display()))?;
        let existing = read_target(extension, &file.target).with_context(|| {
            format!(
                "{} exists and AoE cannot tell whether it installed it; AoE left it untouched",
                extension.host_path(&file.target).display()
            )
        })?;
        if let Some(current) = existing {
            if !record
                .as_ref()
                .is_some_and(|record| record.owns(&file.target, &current))
            {
                bail!(
                    "{} already exists and AoE did not install it; AoE left it untouched. Move it away, or remove the extension, and try again",
                    extension.host_path(&file.target).display()
                );
            }
        }
        planned.push((file, contents));
    }
    for (file, contents) in &planned {
        crate::session::replace_file_no_follow(
            &extension.config_dir,
            Path::new(&file.target),
            contents,
        )
        .with_context(|| format!("writing {}", extension.host_path(&file.target).display()))?;
    }
    save_record(&Record {
        schema_version: RECORD_SCHEMA_VERSION,
        plugin_id: extension.plugin_id.clone(),
        plugin_version: extension.plugin_version.clone(),
        tool: extension.tool.clone(),
        config_dir: extension.config_dir.clone(),
        choice: Choice::Installed,
        files: planned
            .iter()
            .map(|(file, contents)| RecordedFile {
                target: file.target.clone(),
                sha256: digest(contents),
            })
            .collect(),
    })
}

/// Record that the user does not want this extension, so the offer is not
/// repeated for this plugin and tool.
///
/// Declining an update keeps the files AoE installed and still owns; only the
/// recorded version moves to the one the user declined.
pub fn skip(extension: &Extension) -> Result<()> {
    if let Some(mut record) = load_record(&extension.plugin_id, &extension.tool)?
        .filter(|record| record.choice == Choice::Installed && !record.files.is_empty())
    {
        record.plugin_version = extension.plugin_version.clone();
        record.config_dir = extension.config_dir.clone();
        return save_record(&record);
    }
    save_record(&Record {
        schema_version: RECORD_SCHEMA_VERSION,
        plugin_id: extension.plugin_id.clone(),
        plugin_version: extension.plugin_version.clone(),
        tool: extension.tool.clone(),
        config_dir: extension.config_dir.clone(),
        choice: Choice::Skipped,
        files: Vec::new(),
    })
}

/// Remove the files AoE installed and still owns.
///
/// A file whose contents no longer match the record belongs to whoever changed
/// it, so it stays and the record is dropped: the extension is no longer AoE's.
pub fn uninstall(extension: &Extension) -> Result<Uninstall> {
    let Some(record) = load_record(&extension.plugin_id, &extension.tool)? else {
        return Ok(Uninstall::default());
    };
    let outcome = remove_recorded(&record)?;
    delete_record(&extension.plugin_id, &extension.tool)?;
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
        delete_record(&record.plugin_id, &record.tool)?;
    }
    Ok(outcome)
}

fn remove_recorded(record: &Record) -> Result<Uninstall> {
    let extension = Extension {
        plugin_id: record.plugin_id.clone(),
        plugin_version: record.plugin_version.clone(),
        tool: record.tool.clone(),
        display_name: record.tool.clone(),
        plugin_dir: PathBuf::new(),
        config_dir: record.config_dir.clone(),
        files: Vec::new(),
    };
    let mut outcome = Uninstall::default();
    for file in &record.files {
        let Some(current) = read_target(&extension, &file.target)? else {
            continue;
        };
        if digest(current.as_bytes()) == file.sha256 {
            std::fs::remove_file(extension.host_path(&file.target)).with_context(|| {
                format!("removing {}", extension.host_path(&file.target).display())
            })?;
            outcome
                .removed
                .push(extension.host_path(&file.target).display().to_string());
        } else {
            outcome
                .kept
                .push(extension.host_path(&file.target).display().to_string());
        }
    }
    Ok(outcome)
}

fn read_target(extension: &Extension, target: &str) -> Result<Option<String>> {
    crate::session::read_file_no_follow(&extension.config_dir, Path::new(target))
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
            Extension {
                plugin_id: "acme.omp".to_string(),
                plugin_version: version.to_string(),
                tool: "omp".to_string(),
                display_name: "OMP".to_string(),
                plugin_dir: self.plugin_dir.clone(),
                config_dir: self.temp.path().join(".omp/agent"),
                files: vec![
                    ExtensionFile {
                        source: SOURCE.to_string(),
                        target: FIRST.to_string(),
                    },
                    ExtensionFile {
                        source: SOURCE.to_string(),
                        target: SECOND.to_string(),
                    },
                ],
            }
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
