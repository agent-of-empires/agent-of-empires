//! Pre-trusting project folders so agents skip their folder-trust prompt.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aoe_plugin_api::agent_integration::{
    parse_trust_pointer, AgentTrustDeclaration, AgentTrustLocation, AgentTrustSandbox,
    AgentTrustValue, TrustPointer,
};
use serde_json::Value;

use super::codex::{read_codex_config, with_codex_config_lock, write_codex_config};
use super::config_io::{
    object_at, parse_json_or_empty, same_destination, with_config_lock_policy, SymlinkPolicy,
};
use super::resolve_config_dir_override;

/// Opens `path` for an in-place write when it is a regular file with one link, else
/// `None`. The open never blocks (a planted FIFO with no reader fails instead of
/// hanging the launch) and never follows a link.
pub(crate) fn open_regular_for_write(path: &Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    match opened {
        Ok(file) => {
            let metadata = file.metadata()?;
            Ok((metadata.is_file() && metadata.nlink() == 1).then_some(file))
        }
        // A symlink, or a FIFO nobody reads.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENXIO)) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("opening {}", path.display())),
    }
}

/// Overwrites `path` through the same inode, for a file a running container may
/// already mount by inode. Anything but a lone regular file (a link, a FIFO, a
/// hardlink to another file) is refused, never replaced or written through.
///
/// The payload is one `write_all` after `set_len(0)`; an interrupted write can leave
/// empty or partial JSON. The staged declared-trust reader recovers on JSON EOF errors.
fn write_in_place(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = open_regular_for_write(path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "staged trust file {} is not a lone regular file; remove the session's container and relaunch",
            path.display()
        )
    })?;
    file.set_len(0)?;
    file.write_all(content)
        .with_context(|| format!("writing {} in place", path.display()))
}

/// Merge-edits a JSON config under its lock, writing only when `edit` changed it.
/// The write replaces the file atomically, or keeps its inode with `in_place`.
fn edit_json(
    path: &Path,
    policy: SymlinkPolicy,
    in_place: bool,
    lock_path: &Path,
    parse: impl FnOnce(Option<String>) -> Result<Value>,
    edit: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<()>,
    root_error: &str,
) -> Result<bool> {
    with_config_lock_policy(lock_path, "json.lock", policy, || {
        let content = if in_place {
            let (dir, name) = path
                .parent()
                .zip(path.file_name())
                .with_context(|| format!("{} has no parent or file name", path.display()))?;
            // The no-follow string reader treats invalid UTF-8 as absence,
            // which would let this edit overwrite the mounted file.
            crate::session::read_file_no_follow_bytes(dir, Path::new(name))?
                .map(String::from_utf8)
                .transpose()
                .with_context(|| format!("decoding {} as UTF-8", path.display()))?
        } else {
            policy.read(path)?
        };
        let mut config = parse(content)?;
        let before = config.clone();
        edit(
            config
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("{root_error}"))?,
        )?;
        if config == before {
            return Ok(false);
        }
        let content = serde_json::to_string_pretty(&config)?;
        if in_place {
            write_in_place(path, content.as_bytes())?;
        } else {
            policy.write(path, content.as_bytes())?;
        }
        Ok(true)
    })
}

/// A torn file reads as empty, so it cannot block a launch.
fn edit_json_config(
    path: &Path,
    policy: SymlinkPolicy,
    lock_path: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, Value>),
    root_error: &str,
) -> Result<bool> {
    edit_json(
        path,
        policy,
        false,
        lock_path,
        |content| Ok(parse_json_or_empty(content, path)),
        |root| {
            edit(root);
            Ok(())
        },
        root_error,
    )
}

/// Merge `security.folderTrust.enabled = false` into a sandbox-staged Gemini
/// `settings.json`, whose container would otherwise re-prompt on every launch (#472).
pub fn disable_gemini_folder_trust(settings_path: &Path) -> Result<()> {
    // Staged for one container, so always inside a bind the agent can write.
    let written = edit_json_config(
        settings_path,
        SymlinkPolicy::Never,
        settings_path,
        |root| {
            object_at(object_at(root, "security"), "folderTrust")
                .insert("enabled".to_string(), Value::Bool(false));
        },
        "Settings file root is not a JSON object",
    )?;
    if written {
        tracing::info!(target: "hooks.install",
            "Disabled Gemini folder trust in {}", settings_path.display());
    }
    Ok(())
}

/// Merge `[projects."<project_path>"].trust_level = "trusted"` into Codex's
/// `config.toml`. `project_path` is the cwd Codex sees (inside a sandbox, the
/// container path).
pub fn trust_codex_project(
    config_path: &Path,
    project_path: &str,
    policy: SymlinkPolicy,
) -> Result<()> {
    with_codex_config_lock(config_path, policy, || {
        let mut config = read_codex_config(config_path, policy)?;
        let before = config.to_string();

        let projects = config.as_table_mut().entry("projects").or_insert_with(|| {
            let mut projects = toml_edit::Table::new();
            // Implicit so only the `[projects."<path>"]` sub-table renders.
            projects.set_implicit(true);
            toml_edit::Item::Table(projects)
        });
        let projects = projects
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("Codex projects key is not a TOML table"))?;
        if !projects
            .get(project_path)
            .is_some_and(toml_edit::Item::is_table)
        {
            projects.insert(
                project_path,
                toml_edit::Item::Table(toml_edit::Table::new()),
            );
        }
        projects
            .get_mut(project_path)
            .and_then(toml_edit::Item::as_table_mut)
            .ok_or_else(|| {
                anyhow::anyhow!("Codex projects.{project_path} entry is not a TOML table")
            })?
            .insert("trust_level", toml_edit::value("trusted"));

        if config.to_string() == before {
            return Ok(());
        }
        write_codex_config(config_path, &config, policy)?;
        tracing::info!(target: "hooks.install",
            "Marked {} trusted in Codex config {}", project_path, config_path.display());
        Ok(())
    })
}

/// Merge `projects."<project_path>".hasTrustDialogAccepted = true` into Claude
/// Code's `.claude.json`, which also holds its onboarding state. A persisted
/// entry, unlike `CLAUDE_CODE_SANDBOXED`, lets the repo's own permission rules load.
/// Writes trust records only, never MCP definitions: MCP servers reach sandboxed
/// agents only through ACP forwarding.
pub fn trust_claude_project(
    config_path: &Path,
    project_path: &str,
    policy: SymlinkPolicy,
) -> Result<()> {
    let written = edit_json_config(
        config_path,
        policy,
        &policy.lock_path(config_path)?,
        |root| {
            object_at(object_at(root, "projects"), project_path)
                .insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
        },
        "Claude config root is not a JSON object",
    )?;
    if written {
        tracing::info!(target: "hooks.install",
            "Marked {} trusted in Claude config {}", project_path, config_path.display());
    }
    Ok(())
}

/// Merge `"<project_path>": "TRUST_FOLDER"` into Gemini's `trustedFolders.json`:
/// the per-path counterpart that the host uses instead of disabling trust globally.
pub fn trust_gemini_project(
    trusted_folders_path: &Path,
    project_path: &str,
    policy: SymlinkPolicy,
) -> Result<()> {
    let written = edit_json_config(
        trusted_folders_path,
        policy,
        &policy.lock_path(trusted_folders_path)?,
        |root| {
            root.insert(
                project_path.to_string(),
                Value::String("TRUST_FOLDER".to_string()),
            );
        },
        "Gemini trustedFolders root is not a JSON object",
    )?;
    if written {
        tracing::info!(target: "hooks.install",
            "Marked {} trusted in Gemini trustedFolders {}",
            project_path, trusted_folders_path.display());
    }
    Ok(())
}

/// Where a declared (plugin or bundled fallback) trust record lives: for `config_dir_or_home` the
/// session's config dir, else the declared env var's dir, else `home`.
pub fn declared_trust_path(
    trust: &AgentTrustDeclaration,
    home: &Path,
    host_env: &[String],
    config_dir: Option<&Path>,
) -> PathBuf {
    if trust.location == AgentTrustLocation::Home {
        return home.join(&trust.file);
    }
    config_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            trust
                .config_dir_env_var
                .as_deref()
                .and_then(|var| resolve_config_dir_override(var, host_env))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| home.to_path_buf())
        .join(&trust.file)
}

/// The per-session directory a plugin-declared agent's sandbox config is staged in:
/// `config/` holds its hooks file and `home/` its trust file.
pub fn declared_sandbox_dir(instance_id: &str) -> Result<PathBuf> {
    crate::session::validate_instance_id(instance_id)
        .map_err(|e| anyhow::anyhow!("unsafe AOE_INSTANCE_ID {instance_id:?}: {e}"))?;
    Ok(crate::session::get_app_dir()?
        .join("sandbox-declared")
        .join(instance_id))
}

/// Whether a sandbox launch gets the declared record.
pub fn declared_trust_applies_in_sandbox(trust: &AgentTrustDeclaration, yolo: bool) -> bool {
    match trust.sandbox {
        AgentTrustSandbox::Always => true,
        AgentTrustSandbox::YoloOnly => yolo,
    }
}

/// Whether `path` is the trust file of a built-in agent other than `agent_name`, at
/// its default, environment or `session.agent_config_dir` location, so a plugin
/// cannot pre-trust folders for another agent.
pub fn is_other_builtin_trust_file(
    path: &Path,
    agent_name: &str,
    home: &Path,
    host_env: &[String],
    session: &crate::session::config::SessionConfig,
) -> bool {
    let from_env = |var: &str| resolve_config_dir_override(var, host_env).map(PathBuf::from);
    let builtin = [
        (
            "claude",
            from_env("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.to_path_buf()),
            ".claude.json",
        ),
        (
            "codex",
            from_env("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            "config.toml",
        ),
        ("gemini", home.join(".gemini"), "trustedFolders.json"),
    ];
    builtin
        .iter()
        .filter(|(name, ..)| *name != agent_name)
        .any(|(name, dir, file)| {
            same_destination(path, &dir.join(file))
                || session
                    .agent_config_dir_for(name, home)
                    .is_some_and(|dir| same_destination(path, &dir.join(file)))
        })
        || (agent_name != "gemini"
            && from_env("GEMINI_CLI_TRUSTED_FOLDERS_PATH")
                .is_some_and(|file| same_destination(path, &file)))
}

/// Writes a declared (plugin or bundled fallback) trust leaf, with the project path as one object
/// key, or appends the project path to the declared list unless it is already there.
///
/// Strict where the built-in writers are lenient: a malformed file, a non-object on the pointer
/// or a non-list to append to is an error, never replaced. The host picks `policy`.
pub fn write_declared_trust(
    path: &Path,
    trust: &AgentTrustDeclaration,
    project_path: &str,
    policy: SymlinkPolicy,
) -> Result<()> {
    write_declared_trust_with(path, trust, project_path, policy, false)
}

/// [`write_declared_trust`] for the staged sandbox file: never follows a link, and
/// keeps the file's inode, which a reused container may still mount. Recovers empty
/// or truncated JSON on parser EOF; invalid UTF-8 and other parse errors leave
/// the file untouched.
pub fn write_declared_trust_in_place(
    path: &Path,
    trust: &AgentTrustDeclaration,
    project_path: &str,
) -> Result<()> {
    write_declared_trust_with(path, trust, project_path, SymlinkPolicy::Never, true)
}

fn write_declared_trust_with(
    path: &Path,
    trust: &AgentTrustDeclaration,
    project_path: &str,
    policy: SymlinkPolicy,
    in_place: bool,
) -> Result<()> {
    let pointer = parse_trust_pointer(&trust.pointer)
        .ok_or_else(|| anyhow::anyhow!("invalid trust pointer {:?}", trust.pointer))?;
    let (append, segments) = match pointer {
        TrustPointer::Leaf(segments) => (false, segments),
        TrustPointer::Append(segments) => (true, segments),
    };
    let (leaf, parents) = segments
        .split_last()
        .ok_or_else(|| anyhow::anyhow!("empty trust pointer"))?;
    let leaf_value = match &trust.value {
        AgentTrustValue::Bool(value) => Value::Bool(*value),
        AgentTrustValue::String(value) => Value::String(value.clone()),
    };
    let written = edit_json(
        path,
        policy,
        in_place,
        &policy.lock_path(path)?,
        |content| {
            let Some(content) = content else {
                return Ok(Value::Object(Default::default()));
            };
            match serde_json::from_str(&content) {
                // Only recover EOF. Serde_json classifies depth and numeric range
                // limits as syntax errors, even for well-formed JSON.
                Err(err) if in_place && err.is_eof() => {
                    tracing::warn!(target: "hooks.install",
                        "Recovering incomplete staged trust file {}: {}", path.display(), err);
                    Ok(Value::Object(Default::default()))
                }
                parsed => parsed.with_context(|| format!("parsing JSON in {}", path.display())),
            }
        },
        |root| {
            let key_for = |segment: &str| {
                if segment == "{path}" {
                    project_path.to_string()
                } else {
                    segment.to_string()
                }
            };
            let mut node = root;
            for segment in parents {
                let key = key_for(segment);
                node = node
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(Default::default()))
                    .as_object_mut()
                    .ok_or_else(|| {
                        anyhow::anyhow!("{key:?} in {} is not a JSON object", path.display())
                    })?;
            }
            if !append {
                node.insert(key_for(leaf), leaf_value);
                return Ok(());
            }
            let list = node
                .entry(leaf.to_string())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| {
                    anyhow::anyhow!("{leaf:?} in {} is not a JSON array", path.display())
                })?;
            if !list
                .iter()
                .any(|entry| entry.as_str() == Some(project_path))
            {
                list.push(Value::String(project_path.to_string()));
            }
            Ok(())
        },
        "Trust file root is not a JSON object",
    )?;
    if written {
        tracing::info!(target: "hooks.install",
            "Marked {} trusted in {}", project_path, path.display());
    }
    Ok(())
}

/// Pre-trust `project_path` in the agent's real host config.
///
/// `config_dir` (the session's `agent_config_dir`) wins over the agent's
/// config-dir env var: a wrapper that exports the variable itself does so after
/// AoE picked a file. Agents without a folder-trust prompt are a no-op.
pub fn trust_host_project(
    agent_name: &str,
    home: &Path,
    host_env: &[String],
    config_dir: Option<&Path>,
    project_path: &str,
) -> Result<()> {
    let declared = || config_dir.map(Path::to_path_buf);
    let from_env = |var: &str| resolve_config_dir_override(var, host_env).map(PathBuf::from);
    match agent_name {
        "codex" => trust_codex_project(
            &declared()
                .or_else(|| from_env("CODEX_HOME"))
                .unwrap_or_else(|| home.join(".codex"))
                .join("config.toml"),
            project_path,
            SymlinkPolicy::Follow,
        ),
        // Gemini's env var names the file rather than its directory.
        "gemini" => trust_gemini_project(
            &config_dir
                .map(|dir| dir.join("trustedFolders.json"))
                .or_else(|| from_env("GEMINI_CLI_TRUSTED_FOLDERS_PATH"))
                .unwrap_or_else(|| home.join(".gemini").join("trustedFolders.json")),
            project_path,
            SymlinkPolicy::Follow,
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_support::{assert_not_rewritten, read_json};
    use crate::session::test_support::EnvGuard;
    use tempfile::TempDir;

    #[test]
    fn trust_codex_project_merges_project_table() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "model = \"gpt-5.3-codex\"\n\n[projects.\"/other/path\"]\ntrust_level = \"trusted\"\n",
        )
        .unwrap();
        let trust = || trust_codex_project(&path, "/workspace/wt", SymlinkPolicy::Follow).unwrap();

        trust();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#"[projects."/workspace/wt"]"#), "{text}");
        let config: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(config["model"].as_str(), Some("gpt-5.3-codex"));
        assert_eq!(
            config["projects"]["/other/path"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            config["projects"]["/workspace/wt"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_not_rewritten(&path, trust);
    }

    #[test]
    fn trust_claude_project_merges_into_existing_config() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".claude.json");
        let trust = || trust_claude_project(&path, "/workspace/wt", SymlinkPolicy::Follow).unwrap();

        // A half-written config must not block the launch.
        std::fs::write(&path, "{not json").unwrap();
        trust();
        assert_eq!(
            read_json(&path)["projects"]["/workspace/wt"]["hasTrustDialogAccepted"],
            true
        );

        std::fs::write(
            &path,
            r#"{"hasCompletedOnboarding":true,"projects":{"/other":{"hasTrustDialogAccepted":true,"allowedTools":["Bash"]}}}"#,
        )
        .unwrap();
        trust();
        let config = read_json(&path);
        assert_eq!(config["hasCompletedOnboarding"], true);
        assert_eq!(
            config["projects"]["/workspace/wt"]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(config["projects"]["/other"]["allowedTools"][0], "Bash");
        assert_not_rewritten(&path, trust);
    }

    /// `Follow` keeps a dotfiles link working; `Never` replaces a link planted
    /// in a container-writable bind instead of writing through it.
    #[cfg(unix)]
    #[test]
    fn trust_claude_project_symlink_policies() {
        let tmp = TempDir::new().unwrap();
        let dotfiles = tmp.path().join("dotfiles.json");
        std::fs::write(&dotfiles, "{}").unwrap();
        let host_config = tmp.path().join("host.claude.json");
        std::os::unix::fs::symlink(&dotfiles, &host_config).unwrap();
        trust_claude_project(&host_config, "/workspace/wt", SymlinkPolicy::Follow).unwrap();
        assert!(std::fs::symlink_metadata(&host_config)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            read_json(&dotfiles)["projects"]["/workspace/wt"]["hasTrustDialogAccepted"],
            true
        );

        let outside = tmp.path().join("host-secret");
        let host_json = r#"{"projects":{"/host/secret":{"hasTrustDialogAccepted":true}}}"#;
        std::fs::write(&outside, host_json).unwrap();
        let bind = tmp.path().join("bind");
        std::fs::create_dir(&bind).unwrap();
        let planted = bind.join(".claude.json");
        std::os::unix::fs::symlink(&outside, &planted).unwrap();

        trust_claude_project(&planted, "/workspace/wt", SymlinkPolicy::Never).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), host_json);
        assert!(!std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink());
        let written = read_json(&planted);
        assert_eq!(
            written["projects"]["/workspace/wt"]["hasTrustDialogAccepted"],
            true
        );
        assert_eq!(written.as_object().unwrap().len(), 1);
        assert!(
            written["projects"].get("/host/secret").is_none(),
            "link target not merged"
        );

        // A link on the lock sidecar fails the write closed.
        let locked = bind.join("locked.claude.json");
        std::os::unix::fs::symlink(&outside, bind.join("locked.claude.json.lock")).unwrap();
        assert!(trust_claude_project(&locked, "/workspace/wt", SymlinkPolicy::Never).is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), host_json);
    }

    #[test]
    #[serial_test::serial(shell_env)]
    fn trust_host_project_routes_per_agent() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        trust_host_project("gemini", home, &[], None, "/repo").unwrap();
        trust_host_project("opencode", home, &[], None, "/repo").unwrap();
        assert!(home.join(".gemini/trustedFolders.json").exists());
        assert_eq!(
            std::fs::read_dir(home).unwrap().count(),
            1,
            "opencode writes nothing"
        );
    }

    fn declared_trust(pointer: &str, value: AgentTrustValue) -> AgentTrustDeclaration {
        AgentTrustDeclaration {
            file: ".example.json".into(),
            location: aoe_plugin_api::agent_integration::AgentTrustLocation::ConfigDirOrHome,
            config_dir_env_var: Some("EXAMPLE_CONFIG_DIR".into()),
            pointer: pointer.into(),
            value,
            sandbox: AgentTrustSandbox::YoloOnly,
        }
    }

    #[test]
    fn bundled_claude_trust_matches_the_sandbox_writer() {
        let tmp = TempDir::new().unwrap();
        let declared = tmp.path().join("declared.json");
        let sandbox = tmp.path().join("sandbox.json");
        for path in [&declared, &sandbox] {
            std::fs::write(path, r#"{"projects":{"/other":{"x":1}},"keep":1}"#).unwrap();
        }
        let trust = crate::plugin::bundled_agents::definition("claude")
            .unwrap()
            .trust
            .expect("declared trust");
        let project = "/work/a b/~1";
        write_declared_trust(&declared, trust, project, SymlinkPolicy::Follow).unwrap();
        trust_claude_project(&sandbox, project, SymlinkPolicy::Follow).unwrap();
        assert_eq!(read_json(&declared), read_json(&sandbox));
        assert_eq!(
            read_json(&declared)["projects"][project]["hasTrustDialogAccepted"],
            true
        );
    }

    #[test]
    fn declared_trust_inserts_the_path_as_one_key() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        std::fs::write(
            &path,
            r#"{"projects":{"/other":{"trusted":true}},"keep":1}"#,
        )
        .unwrap();
        let trust = declared_trust("/projects/{path}/trusted", AgentTrustValue::Bool(true));
        write_declared_trust(&path, &trust, "/work/a b/~1", SymlinkPolicy::Follow).unwrap();
        let config = read_json(&path);
        assert_eq!(config["projects"]["/work/a b/~1"]["trusted"], true);
        assert_eq!(config["projects"]["/other"]["trusted"], true);
        assert_eq!(config["keep"], 1);
        assert_eq!(config["projects"].as_object().unwrap().len(), 2);
        assert_not_rewritten(&path, || {
            write_declared_trust(&path, &trust, "/work/a b/~1", SymlinkPolicy::Follow).unwrap()
        });

        let fresh = tmp.path().join("fresh.json");
        let string = declared_trust("/trusted/{path}", AgentTrustValue::String("YES".into()));
        write_declared_trust(&fresh, &string, "/repo", SymlinkPolicy::Follow).unwrap();
        assert_eq!(read_json(&fresh)["trusted"]["/repo"], "YES");
    }

    #[test]
    fn declared_trust_appends_the_path_once() {
        let tmp = TempDir::new().unwrap();
        let list = declared_trust(
            "/trustedWorkspaces/-",
            AgentTrustValue::String("{path}".into()),
        );
        let path = tmp.path().join("settings.json");
        write_declared_trust(&path, &list, "/repo", SymlinkPolicy::Follow).unwrap();
        std::fs::write(&path, r#"{"trustedWorkspaces":["/other"],"keep":1}"#).unwrap();
        for _ in 0..2 {
            write_declared_trust(&path, &list, "/repo", SymlinkPolicy::Follow).unwrap();
        }
        let config = read_json(&path);
        assert_eq!(
            config["trustedWorkspaces"],
            serde_json::json!(["/other", "/repo"])
        );
        assert_eq!(config["keep"], 1);
        assert_not_rewritten(&path, || {
            write_declared_trust(&path, &list, "/repo", SymlinkPolicy::Follow).unwrap()
        });

        for content in [
            r#"{"trustedWorkspaces":"/repo"}"#,
            r#"{"trustedWorkspaces":{}}"#,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(write_declared_trust(&path, &list, "/repo", SymlinkPolicy::Follow).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn declared_trust_fails_closed_on_unexpected_content() {
        let tmp = TempDir::new().unwrap();
        let trust = declared_trust("/projects/{path}/trusted", AgentTrustValue::Bool(true));
        for (content, label) in [
            ("", "empty"),
            ("  ", "whitespace"),
            ("{not json", "malformed"),
            (r#"{"projects":{"/repo":{"trusted":"#, "interrupted"),
            ("[]", "array root"),
            (r#"{"projects":[]}"#, "array intermediate"),
            (r#"{"projects":{"/repo":"yes"}}"#, "string intermediate"),
            (r#"{"projects":null}"#, "null intermediate"),
        ] {
            let path = tmp.path().join(format!("{}.json", label.replace(' ', "-")));
            std::fs::write(&path, content).unwrap();
            assert!(
                write_declared_trust(&path, &trust, "/repo", SymlinkPolicy::Follow).is_err(),
                "{label}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content, "{label}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn declared_trust_symlink_policies() {
        let tmp = TempDir::new().unwrap();
        let trust = declared_trust("/projects/{path}/trusted", AgentTrustValue::Bool(true));
        let dotfiles = tmp.path().join("dotfiles.json");
        std::fs::write(&dotfiles, "{}").unwrap();
        let linked = tmp.path().join("linked.json");
        std::os::unix::fs::symlink(&dotfiles, &linked).unwrap();
        write_declared_trust(&linked, &trust, "/repo", SymlinkPolicy::Follow).unwrap();
        assert!(std::fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(read_json(&dotfiles)["projects"]["/repo"]["trusted"], true);

        let outside = tmp.path().join("host-secret");
        std::fs::write(&outside, "{}").unwrap();
        let bind = tmp.path().join("bind");
        std::fs::create_dir(&bind).unwrap();
        let planted = bind.join(".example.json");
        std::os::unix::fs::symlink(&outside, &planted).unwrap();
        write_declared_trust(&planted, &trust, "/repo", SymlinkPolicy::Never).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{}");
        assert!(!std::fs::symlink_metadata(&planted)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(read_json(&planted)["projects"]["/repo"]["trusted"], true);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(shell_env)]
    fn declared_trust_never_targets_another_builtin_agents_file() {
        let _guard = EnvGuard::unset(&[
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "GEMINI_CLI_TRUSTED_FOLDERS_PATH",
        ]);
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let env = [format!("CLAUDE_CONFIG_DIR={}", home.join("cfg").display())];
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::os::unix::fs::symlink(home.join(".gemini"), home.join("alias")).unwrap();
        for (path, env, agent, refused) in [
            (home.join(".claude.json"), &[][..], "example", true),
            (home.join("cfg/.claude.json"), &env[..], "example", true),
            (home.join(".claude.json"), &env[..], "example", false),
            (
                home.join(".gemini/trustedFolders.json"),
                &[][..],
                "example",
                true,
            ),
            (home.join(".codex/config.toml"), &[][..], "example", true),
            (home.join(".claude.json"), &[][..], "claude", false),
            (home.join(".CLAUDE.json"), &[][..], "example", true),
            (home.join(".example.json"), &[][..], "example", false),
            // An alias of a built-in's directory, before its file exists.
            (
                home.join("alias/trustedFolders.json"),
                &[][..],
                "example",
                true,
            ),
            (home.join("alias/other.json"), &[][..], "example", false),
        ] {
            assert_eq!(
                is_other_builtin_trust_file(&path, agent, home, env, &Default::default()),
                refused,
                "{} {agent}",
                path.display()
            );
        }
    }

    fn staged_trust() -> AgentTrustDeclaration {
        declared_trust("/projects/{path}/trusted", AgentTrustValue::Bool(true))
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_recovers_interrupted_json_without_replacing_inode() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        for content in ["", "  ", "{", r#"{"projects":{"/repo":{"trusted":"#] {
            std::fs::write(&path, content).unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();

            write_declared_trust_in_place(&path, &staged_trust(), "/repo").unwrap();

            assert_eq!(
                read_json(&path),
                serde_json::json!({"projects": {"/repo": {"trusted": true}}})
            );
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_rejects_invalid_utf8_and_non_eof_parse_errors_without_changing_file() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        // Well-formed JSON with nesting beyond serde_json's default depth limit.
        let deep = format!(r#"{{"keep":{}0{}}}"#, "[".repeat(256), "]".repeat(256));
        for (content, label) in [
            (deep.as_bytes(), "excess nesting"),
            (br#"{"keep":1e1000}"#, "number out of range"),
            (b"{not json", "non-EOF syntax error"),
            (b"{\"keep\":\"\xff\"}", "invalid UTF-8"),
            (b"{\"keep\":\"\xc3", "truncated UTF-8"),
        ] {
            std::fs::write(&path, content).unwrap();
            let inode = std::fs::metadata(&path).unwrap().ino();

            assert!(
                write_declared_trust_in_place(&path, &staged_trust(), "/repo").is_err(),
                "{label}"
            );

            assert_eq!(std::fs::read(&path).unwrap(), content, "{label}");
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode, "{label}");
        }
    }

    #[test]
    fn in_place_write_rejects_valid_json_with_incompatible_structure() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        for content in [
            "[]",
            r#"{"projects":[]}"#,
            r#"{"projects":{"/repo":"yes"}}"#,
            r#"{"projects":null}"#,
        ] {
            std::fs::write(&path, content).unwrap();

            assert!(write_declared_trust_in_place(&path, &staged_trust(), "/repo").is_err());

            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_merges_valid_json_without_losing_data() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        std::fs::write(
            &path,
            r#"{"projects":{"/other":{"trusted":true},"/repo":{"keep":2}},"keep":1}"#,
        )
        .unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();

        write_declared_trust_in_place(&path, &staged_trust(), "/repo").unwrap();

        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "projects": {"/other": {"trusted": true}, "/repo": {"keep": 2, "trusted": true}},
                "keep": 1
            })
        );
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_not_rewritten(&path, || {
            write_declared_trust_in_place(&path, &staged_trust(), "/repo").unwrap()
        });
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_refuses_a_planted_fifo_without_blocking() {
        use std::os::unix::fs::FileTypeExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(".example.json");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits_truncate(0o644)).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let target = path.clone();
        std::thread::spawn(move || {
            let result = write_declared_trust_in_place(&target, &staged_trust(), "/repo");
            _ = done.send(result.map_err(|e| format!("{e:#}")));
        });

        let result = finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the write must not block on a FIFO");

        assert!(result.is_err());
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo());
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_never_rewrites_a_hardlinked_file() {
        use std::os::unix::fs::MetadataExt;
        let tmp = TempDir::new().unwrap();
        let other = tmp.path().join("other.json");
        std::fs::write(&other, r#"{"keep":true}"#).unwrap();
        let path = tmp.path().join(".example.json");
        std::fs::hard_link(&other, &path).unwrap();

        assert!(write_declared_trust_in_place(&path, &staged_trust(), "/repo").is_err());

        assert_eq!(std::fs::read_to_string(&other).unwrap(), r#"{"keep":true}"#);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"keep":true}"#);
        assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 2);
    }
}
