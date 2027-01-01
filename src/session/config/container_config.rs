//! Container configuration building for sandboxed sessions.
//!
//! Standalone functions for computing Docker volume mounts and building
//! `ContainerConfig` structs. Includes sandbox directory sync, agent config
//! mounting, and credential extraction.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};

use crate::containers::{ContainerConfig, EnvEntry, NamedVolumeMount, RunPolicy, VolumeMount};
use crate::git::GitWorktree;
use crate::session::config::{SharedCredentialMode, VolumeIgnoresStrategy};
use crate::session::sandbox_login::credential::{bundled_credential, bundled_login, Credential};
use crate::session::sandbox_login::{claude, now_ms, AgentLogin, CredentialState, LaunchAuth};

use crate::hooks::SymlinkPolicy;
use crate::session::environment::collect_environment;
use crate::session::instance::SandboxInfo;

mod seed;
use seed::{sync_agent_config, NativeStateBoundary};
/// Subdirectory name inside each agent's config dir for sandbox config.
pub(crate) const SANDBOX_SUBDIR: &str = "sandbox";
pub(crate) const SANDBOX_PRIVATE_SUBDIR: &str = "sandbox-v2";
/// The home directory every sandbox runs under.
pub(crate) const CONTAINER_HOME: &str = "/root";
pub const CURRENT_SANDBOX_STORE_GENERATION: u8 = 2;
/// Names the bind-mounted hook directory a plugin provider writes into.
pub(crate) const INTEGRATION_DIR_ENV: &str = "AOE_INTEGRATION_DIR";

/// Content seeded into the Claude sandbox `.sandbox-gitconfig`. Scoped to github.com;
/// the helper emits credentials only on `get` and only when GH_TOKEN is non-empty, so
/// other remotes and sessions without a forwarded token fall through to normal git
/// behavior.
const SANDBOX_GITCONFIG_SEED: &str = r#"[credential "https://github.com"]
	helper = "!f() { test \"$1\" = get || exit 0; test -n \"$GH_TOKEN\" || exit 0; echo username=x-access-token; echo \"password=$GH_TOKEN\"; }; f"
"#;

/// Positive configuration/resource policy for one native config mount.
/// Runtime paths below are alias guards, never a negative copy policy or proof
/// that a pre-existing sandbox history belongs to its current instance.
#[derive(Clone)]
struct AgentConfigMount {
    tool_name: &'static str,
    host_rel: String,
    container_suffix: String,
    /// The container env var naming this mount, held to `/root/<container_suffix>`.
    config_dir_env_var: Option<String>,
    /// Only these regular configuration files may be refreshed from the host.
    copy_files: Vec<String>,
    seed_files: &'static [(&'static str, &'static str)],
    /// Approved code/resource collections, seeded only while individually absent.
    copy_dirs: Vec<String>,
    home_seed_files: Vec<(&'static str, &'static str)>,
    preserve_files: Vec<String>,
    /// The shared rotating credential, kept to its own separately locked flow.
    credential: Option<&'static Credential>,
    /// The agent's sandbox login, when it has one.
    login: Option<&'static AgentLogin>,
    rewrite_home_paths: Option<aoe_plugin_api::agent_integration::AgentRewriteHomePaths>,
    /// Portable encrypted credentials are published as complete seed-once pairs.
    credential_pairs: &'static [(&'static str, &'static str)],
    /// Seed-once consistent snapshots, not raw database/sidecar copies.
    sqlite_seed_files: &'static [&'static str],
    /// Known native state paths/globs relative to this mount, for resource alias checks.
    native_state_paths: Vec<String>,
    host_process_markers: Vec<String>,
    /// Instruction files whose imports are seeded with them.
    follow_imports_in: Vec<String>,
    retains_native_resume: bool,
}

/// A row of [`BUILTIN_MOUNTS`], written as literals.
struct BuiltinMount {
    tool_name: &'static str,
    host_rel: &'static str,
    container_suffix: &'static str,
    config_dir_env_var: Option<&'static str>,
    copy_files: &'static [&'static str],
    seed_files: &'static [(&'static str, &'static str)],
    copy_dirs: &'static [&'static str],
    preserve_files: &'static [&'static str],
    credential_pairs: &'static [(&'static str, &'static str)],
    sqlite_seed_files: &'static [&'static str],
    native_state_paths: &'static [&'static str],
    host_process_markers: &'static [&'static str],
    follow_imports_in: &'static [&'static str],
    retains_native_resume: bool,
}

fn owned(list: &[impl AsRef<str>]) -> Vec<String> {
    list.iter().map(|item| item.as_ref().to_owned()).collect()
}

impl From<&BuiltinMount> for AgentConfigMount {
    fn from(row: &BuiltinMount) -> Self {
        Self {
            tool_name: row.tool_name,
            host_rel: row.host_rel.to_owned(),
            container_suffix: row.container_suffix.to_owned(),
            config_dir_env_var: row.config_dir_env_var.map(str::to_owned),
            copy_files: owned(row.copy_files),
            seed_files: row.seed_files,
            copy_dirs: owned(row.copy_dirs),
            home_seed_files: Vec::new(),
            preserve_files: owned(row.preserve_files),
            credential: None,
            login: None,
            rewrite_home_paths: None,
            credential_pairs: row.credential_pairs,
            sqlite_seed_files: row.sqlite_seed_files,
            native_state_paths: owned(row.native_state_paths),
            host_process_markers: owned(row.host_process_markers),
            follow_imports_in: owned(row.follow_imports_in),
            retains_native_resume: row.retains_native_resume,
        }
    }
}

/// What a named home seed writes.
pub(crate) fn home_seed_content(seed: aoe_plugin_api::agent_integration::HomeSeed) -> &'static str {
    use aoe_plugin_api::agent_integration::HomeSeed;
    match seed {
        HomeSeed::ClaudeOnboarding => claude::ONBOARDING_SEED,
        HomeSeed::GithubCredentialGitconfig => SANDBOX_GITCONFIG_SEED,
    }
}

/// A declared row; its credential is attached in [`MOUNT_REGISTRY`].
fn declared_mount(
    tool_name: &'static str,
    row: &aoe_plugin_api::agent_integration::AgentSandboxMount,
) -> AgentConfigMount {
    AgentConfigMount {
        tool_name,
        host_rel: row.host_dir.clone(),
        container_suffix: row.container_dir.clone(),
        config_dir_env_var: row.config_dir_env_var.clone(),
        copy_files: row.copy_files.clone(),
        seed_files: &[],
        copy_dirs: row.copy_dirs.clone(),
        home_seed_files: row
            .home_seed_files
            .iter()
            .map(|file| (file.seed.file_name(), home_seed_content(file.seed)))
            .collect(),
        preserve_files: row.preserve_files.clone(),
        credential: None,
        login: None,
        rewrite_home_paths: row.rewrite_home_paths.clone(),
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: row.native_state.clone(),
        host_process_markers: row.host_process_markers.clone(),
        follow_imports_in: row.follow_imports_in.clone(),
        retains_native_resume: row.retains_native_resume,
    }
}

/// Private seed files a tool's credential store keeps beside the shared
/// credential: seeded once, preserved, and never declared by a takeover.
const PRIVATE_SEED_FILES: &[(&str, &[&str])] = &[("antigravity", &["antigravity-oauth-token"])];

fn private_seed_files(tool: &str) -> &'static [&'static str] {
    PRIVATE_SEED_FILES
        .iter()
        .find(|(name, _)| *name == tool)
        .map_or(&[], |(_, files)| files)
}

fn add_private_seed_files(tool: &str, mount: &mut AgentConfigMount) {
    for file in private_seed_files(tool) {
        mount.copy_files.push((*file).to_owned());
        mount.preserve_files.push((*file).to_owned());
    }
}

static MOUNT_REGISTRY: LazyLock<Vec<AgentConfigMount>> = LazyLock::new(|| {
    let mut rows: Vec<AgentConfigMount> = crate::plugin::bundled_agents::sandbox_mounts()
        .map(|(tool, row)| declared_mount(tool, row))
        .chain(BUILTIN_MOUNTS.iter().map(AgentConfigMount::from))
        .collect();
    for row in &mut rows {
        row.credential = bundled_credential(row.tool_name)
            .filter(|credential| credential.declaration().mount == row.container_suffix);
        row.login = row.credential.and(bundled_login(row.tool_name));
        add_private_seed_files(row.tool_name, row);
    }
    rows
});

/// The sole source-copy registry, in table order: the bundled fallbacks'
/// declared rows, then [`BUILTIN_MOUNTS`]. Unknown root files never gain copy
/// authority. Store roots and content roles resolve here, never from a plugin.
fn agent_config_mounts() -> &'static [AgentConfigMount] {
    &MOUNT_REGISTRY
}

type Declaration = aoe_plugin_api::agent_integration::AgentIntegrationContribution;

fn declares_bundled_mounts(entry: &Declaration) -> bool {
    !entry.sandbox_mounts.is_empty() && crate::plugin::bundled_agents::contains(&entry.tool)
}

/// The first field where a takeover's `declared` credential differs from the
/// bundled fallback's. Omitting it inherits the fallback's; only an identical
/// restatement is honoured, so no plugin points the Keychain read, the shared
/// file or the login elsewhere. A tool without a bundled credential honours none.
fn credential_mismatch(
    declared: Option<&aoe_plugin_api::agent_integration::AgentCredentialDeclaration>,
    bundled: Option<&aoe_plugin_api::agent_integration::AgentCredentialDeclaration>,
) -> Option<&'static str> {
    let declared = declared?;
    let Some(bundled) = bundled else {
        return Some(if declared.keychain.is_some() {
            "keychain"
        } else {
            "credential"
        });
    };
    let aoe_plugin_api::agent_integration::AgentCredentialDeclaration {
        mount,
        file,
        expires_at_pointer,
        expires_at_unit,
        required_nonblank_any,
        merge_pointer,
        refresh_expires_at_pointer,
        max_days,
        other_auth_env,
        keychain,
        login,
    } = declared;
    [
        ("mount", *mount == bundled.mount),
        ("file", *file == bundled.file),
        (
            "expires_at_pointer",
            *expires_at_pointer == bundled.expires_at_pointer,
        ),
        (
            "expires_at_unit",
            *expires_at_unit == bundled.expires_at_unit,
        ),
        (
            "required_nonblank_any",
            *required_nonblank_any == bundled.required_nonblank_any,
        ),
        ("merge_pointer", *merge_pointer == bundled.merge_pointer),
        (
            "refresh_expires_at_pointer",
            *refresh_expires_at_pointer == bundled.refresh_expires_at_pointer,
        ),
        ("max_days", *max_days == bundled.max_days),
        ("other_auth_env", *other_auth_env == bundled.other_auth_env),
        ("keychain", *keychain == bundled.keychain),
        ("login", *login == bundled.login),
    ]
    .into_iter()
    .find_map(|(field, same)| (!same).then_some(field))
}

/// The rows `entry` declares, each merged onto the fallback row it pins to.
/// Every row must keep the directories of a row the bundled fallback declares
/// (core rows never qualify), so stores never move, use plain relative paths,
/// leave out the credential and home seed files core owns from its copy and
/// rewrite lists, and follow imports only in copied files that are not
/// preserved; its credential must restate the fallback's. `Err` says why not.
fn pinned_declared_rows(entry: &Declaration) -> Result<Vec<AgentConfigMount>, String> {
    if let Some(field) = credential_mismatch(
        entry.credential.as_ref(),
        bundled_credential(&entry.tool).map(Credential::declaration),
    ) {
        return Err(format!(
            "its credential.{field} differs from the bundled fallback's"
        ));
    }
    let rows = agent_config_mounts();
    let plain = |path: &String| {
        path.is_ascii()
            && Path::new(path)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
    };
    let mut declared_rows = Vec::new();
    for row in &entry.sandbox_mounts {
        let pinned = rows
            .iter()
            .find(|pinned| {
                pinned.tool_name == entry.tool
                    && pinned.host_rel == row.host_dir
                    && pinned.container_suffix == row.container_dir
                    && crate::plugin::bundled_agents::sandbox_mounts().any(|(tool, declared)| {
                        tool == entry.tool
                            && declared.host_dir == row.host_dir
                            && declared.container_dir == row.container_dir
                    })
            })
            .ok_or("a sandbox mount must keep a fallback row's directories")?;
        let rewritten = row
            .rewrite_home_paths
            .as_ref()
            .map_or(&[][..], |rewrite| &rewrite.files[..]);
        let lists = [
            &row.copy_files,
            &row.copy_dirs,
            &row.preserve_files,
            &row.native_state,
            &row.host_process_markers,
            &row.follow_imports_in,
        ];
        if !lists.iter().all(|list| list.iter().all(plain))
            || !rewritten.iter().all(plain)
            || !row
                .follow_imports_in
                .iter()
                .all(|file| row.copy_files.contains(file) && !row.preserve_files.contains(file))
        {
            return Err("sandbox mount paths must be plain ASCII relative paths, and imports followed only in refreshed copy files".into());
        }
        let private_seeds = private_seed_files(pinned.tool_name);
        // Keep private credential seed sources and native-state exclusions host-owned.
        if !private_seeds.is_empty()
            && [
                (&row.copy_files, &pinned.copy_files),
                (&row.copy_dirs, &pinned.copy_dirs),
                (&row.follow_imports_in, &pinned.follow_imports_in),
                (&row.native_state, &pinned.native_state_paths),
            ]
            .into_iter()
            .any(|(declared, allowed)| declared.iter().any(|name| !allowed.contains(name)))
        {
            return Err(
                "a sandbox mount may only narrow the lists that hold a private credential seed"
                    .into(),
            );
        }
        let owned_name = |name: &str| {
            let is = |owned: &str| owned.eq_ignore_ascii_case(name);
            private_seeds.iter().any(|file| is(file))
                || pinned
                    .credential
                    .is_some_and(|credential| is(credential.file()))
                || pinned.credential_pairs.iter().any(|(a, b)| is(a) || is(b))
                || pinned.sqlite_seed_files.iter().any(|f| is(f))
                || pinned.home_seed_files.iter().any(|(file, _)| is(file))
        };
        let names_owned = [&row.copy_files, &row.copy_dirs, &row.preserve_files]
            .into_iter()
            .flatten()
            .chain(rewritten)
            .any(|entry| {
                let path = Path::new(entry);
                [path.components().next(), path.components().next_back()]
                    .into_iter()
                    .flatten()
                    .any(|part| owned_name(&part.as_os_str().to_string_lossy()))
            });
        if names_owned {
            return Err(
                "a sandbox mount must not copy or rewrite a credential or home seed file".into(),
            );
        }
        let mut mount = declared_mount(pinned.tool_name, row);
        // Fallback markers stay skipped, so a takeover only widens the fence.
        for marker in &pinned.host_process_markers {
            if !mount.host_process_markers.contains(marker) {
                mount.host_process_markers.push(marker.clone());
            }
        }
        add_private_seed_files(pinned.tool_name, &mut mount);
        declared_rows.push(AgentConfigMount {
            rewrite_home_paths: mount
                .rewrite_home_paths
                .or_else(|| pinned.rewrite_home_paths.clone()),
            credential: pinned.credential,
            login: pinned.login,
            seed_files: pinned.seed_files,
            credential_pairs: pinned.credential_pairs,
            sqlite_seed_files: pinned.sqlite_seed_files,
            ..mount
        });
    }
    Ok(declared_rows)
}

/// Whether a takeover's `sandbox_mounts` would replace the fallback's rows at
/// launch, which is what consent may list as copied.
pub(crate) fn sandbox_mounts_apply(entry: &Declaration) -> bool {
    declares_bundled_mounts(entry) && pinned_declared_rows(entry).is_ok()
}

/// The rows, as declared, a launch under the takeover `entry` copies for its
/// tool: its own when [`sandbox_mounts_apply`], else the bundled fallback's.
pub(crate) fn launch_sandbox_mounts(
    entry: &Declaration,
) -> Vec<aoe_plugin_api::agent_integration::AgentSandboxMount> {
    if sandbox_mounts_apply(entry) {
        return entry.sandbox_mounts.clone();
    }
    crate::plugin::bundled_agents::sandbox_mounts()
        .filter(|(tool, _)| *tool == entry.tool)
        .map(|(_, mount)| mount.clone())
        .collect()
}

/// The rows a launch seeds: [`agent_config_mounts`], with the rows `declared`
/// lists in place of its tool's when it takes over a bundled fallback; a
/// declaration that does not pin to the fallback's rows is ignored.
fn launch_config_mounts(
    declared: Option<&Declaration>,
) -> std::borrow::Cow<'static, [AgentConfigMount]> {
    let rows = agent_config_mounts();
    let Some(entry) = declared else {
        return rows.into();
    };
    if !declares_bundled_mounts(entry) {
        if let Some(field) = credential_mismatch(
            entry.credential.as_ref(),
            bundled_credential(&entry.tool).map(Credential::declaration),
        ) {
            tracing::warn!(target: "plugin.agents", tool = %entry.tool, field,
                "ignoring a credential declaration that differs from the bundled fallback's");
        }
        return rows.into();
    }
    let mut declared_rows = match pinned_declared_rows(entry) {
        Ok(declared_rows) => declared_rows,
        Err(reason) => {
            tracing::warn!(target: "plugin.agents", tool = %entry.tool,
                reason = %reason, "ignoring a takeover's sandbox_mounts");
            return rows.into();
        }
    };
    let mut merged = Vec::with_capacity(rows.len());
    for row in rows {
        if row.tool_name != entry.tool {
            merged.push(row.clone());
        } else if !declared_rows.is_empty() {
            merged.append(&mut declared_rows);
        }
    }
    merged.into()
}

/// One registry read of the declaration a launch of `tool` running `command`
/// selects, so its mount plan and the store it seeds use the same revision.
#[derive(Clone)]
pub struct LaunchDeclaration {
    tool: String,
    command: Option<String>,
    agent: Option<crate::plugin::agent_integration::DeclaredAgent>,
}

impl LaunchDeclaration {
    pub(crate) fn resolve(
        tool: &str,
        command: Option<&str>,
        session: &super::SessionConfig,
    ) -> Self {
        Self {
            tool: tool.to_owned(),
            command: command.map(str::to_owned),
            agent: declared_sandbox_agent(tool, command, session),
        }
    }

    /// The command a launch of `instance` runs and the declaration it selects,
    /// from one registry read, so a later update cannot split the two.
    pub(crate) fn for_instance(
        instance: &crate::session::Instance,
        registry: &std::sync::Arc<crate::plugin::PluginRegistry>,
    ) -> Result<Self> {
        let agent = instance.declared_agent_from(registry)?;
        let command = if instance.command.is_empty() {
            instance.tool_command_with(agent.as_ref()).into_owned()
        } else {
            instance.command.clone()
        };
        Ok(Self {
            tool: instance.tool.clone(),
            agent: agent
                .filter(|agent| agent.contribution().command.as_deref() == Some(command.as_str())),
            command: Some(command),
        })
    }

    pub(crate) fn tool(&self) -> &str {
        &self.tool
    }

    pub(crate) fn agent(&self) -> Option<&crate::plugin::agent_integration::DeclaredAgent> {
        self.agent.as_ref()
    }

    /// The rows the launch seeds. A launch with no stored command runs its
    /// declaration's own, so only a declaration that names one is selected then.
    fn rows(&self) -> std::borrow::Cow<'static, [AgentConfigMount]> {
        launch_config_mounts(
            self.agent
                .as_ref()
                .map(|agent| agent.contribution())
                .filter(|entry| entry.command.is_some()),
        )
    }
}

/// MCP servers reach sandboxed agents only through ACP forwarding, so Claude's host
/// `.claude.json` is never copied. Other agents' MCP-bearing config files below are
/// still copied verbatim, a known gap.
const BUILTIN_MOUNTS: &[BuiltinMount] = &[
    BuiltinMount {
        tool_name: "opencode",
        host_rel: ".local/share/opencode",
        container_suffix: ".local/share/opencode",
        config_dir_env_var: None,
        copy_files: &["auth.json", "mcp-auth.json"],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["opencode.db*", "storage", "log", "snapshot"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: true,
    },
    BuiltinMount {
        tool_name: "opencode",
        host_rel: ".config/opencode",
        container_suffix: ".config/opencode",
        config_dir_env_var: None,
        copy_files: &["opencode.json", "opencode.jsonc", "config.json"],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &[],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "codex",
        host_rel: ".codex",
        container_suffix: ".codex",
        config_dir_env_var: None,
        copy_files: &["config.toml", "auth.json", "hooks.json", "AGENTS.md"],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &[
            "sessions",
            "archived_sessions",
            "history.jsonl",
            "state_*.sqlite*",
            "session_index.jsonl",
            "shell_snapshots",
            "log",
            "logs",
            "tmp",
        ],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: true,
    },
    BuiltinMount {
        tool_name: "gemini",
        host_rel: ".gemini",
        container_suffix: ".gemini",
        config_dir_env_var: None,
        copy_files: &[
            "settings.json",
            "oauth_creds.json",
            "mcp-oauth-tokens.json",
            "a2a-oauth-tokens.json",
            "keybindings.json",
            "GEMINI.md",
            ".env",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["tmp", "history", "sessions", "cache"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "vibe",
        host_rel: ".vibe",
        container_suffix: ".vibe",
        config_dir_env_var: None,
        copy_files: &["config.toml", ".env", "hooks.toml", "AGENTS.md"],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["logs", "sessions", "history"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "cursor",
        host_rel: ".cursor",
        container_suffix: ".cursor",
        config_dir_env_var: Some("CURSOR_CONFIG_DIR"),
        copy_files: &[
            "cli-config.json",
            "auth.json",
            "mcp-auth.json",
            "mcp-approvals.json",
            "mcp.json",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["chats", "projects", "agent-transcripts", "store.db*"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "copilot",
        host_rel: ".copilot",
        container_suffix: ".copilot",
        config_dir_env_var: None,
        copy_files: &[
            "config.json",
            "config",
            "settings.json",
            "mcp-config.json",
            "lsp-config.json",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["session-state", "sessions", "history.jsonl", "logs"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "pi",
        host_rel: ".pi",
        container_suffix: ".pi",
        config_dir_env_var: None,
        copy_files: &[
            "agent/auth.json",
            "agent/models.json",
            "agent/settings.json",
            "agent/keybindings.json",
            "agent/AGENTS.override.md",
            "agent/AGENTS.md",
            "agent/AGENTS.MD",
            "agent/CLAUDE.md",
            "agent/CLAUDE.MD",
            "agent/SYSTEM.md",
            "agent/APPEND_SYSTEM.md",
        ],
        seed_files: &[],
        copy_dirs: &[
            "agent/extensions",
            "agent/skills",
            "agent/prompts",
            "agent/themes",
            "agent/npm",
            "agent/git",
        ],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["agent/sessions", "agent/pi-debug.log", "agent/tmp"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "omp",
        host_rel: ".omp",
        container_suffix: ".omp",
        config_dir_env_var: None,
        copy_files: &[
            ".env",
            "auth-broker.token",
            "agent/.env",
            "agent/config.yml",
            "agent/config.yaml",
            "agent/settings.json",
            "agent/models.yml",
            "agent/models.yaml",
            "agent/models.json",
            "agent/keybindings.yml",
            "agent/keybindings.yaml",
            "agent/keybindings.json",
            "agent/AGENTS.md",
            "agent/SYSTEM.md",
            "agent/APPEND_SYSTEM.md",
            "agent/TITLE_SYSTEM.md",
            "agent/PERSONALITY.md",
            "agent/RULES.md",
            "agent/WATCHDOG.md",
            "agent/WATCHDOG.yml",
            "agent/WATCHDOG.yaml",
            "agent/mcp.json",
            "agent/.mcp.json",
            "agent/ssh.json",
            "agent/secrets.yml",
            "agent/smithery.json",
            "agent/lsp.json",
            "agent/.lsp.json",
            "agent/lsp.yaml",
            "agent/.lsp.yaml",
            "agent/lsp.yml",
            "agent/.lsp.yml",
            "agent/dap.json",
            "agent/.dap.json",
            "agent/dap.yaml",
            "agent/.dap.yaml",
            "agent/dap.yml",
            "agent/.dap.yml",
            "agent/share.ts",
            "agent/share.js",
            "agent/share.mjs",
        ],
        seed_files: &[],
        copy_dirs: &[
            "agent/extensions",
            "agent/skills",
            "agent/commands",
            "agent/rules",
            "agent/prompts",
            "agent/instructions",
            "agent/hooks",
            "agent/tools",
            "agent/themes",
            "agent/agents",
        ],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &["agent/agent.db"],
        native_state_paths: &[
            "agent/sessions",
            "agent/history.db*",
            "agent/blobs",
            "agent/memories",
            "agent/managed-skills",
            "agent/terminal-sessions",
            "agent/debug",
            "agent/crashes",
        ],
        host_process_markers: &[],
        follow_imports_in: &["agent/AGENTS.md", "agent/WATCHDOG.md"],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "hermes",
        host_rel: ".hermes",
        container_suffix: ".hermes",
        config_dir_env_var: None,
        copy_files: &[
            "config.yaml",
            ".env",
            "auth.json",
            "shell-hooks-allowlist.json",
            "SOUL.md",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &["shell-hooks-allowlist.json"],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        // Hermes native state is declared by its own rule catalogue
        // (`seed/hermes/state.rs`), which registers through `register_home`
        // before this list is ever read.
        native_state_paths: &[],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "droid",
        host_rel: ".factory",
        container_suffix: ".factory",
        config_dir_env_var: None,
        copy_files: &[
            "settings.json",
            "settings.local.json",
            "config.json",
            "hooks.json",
            "mcp.json",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[
            ("auth.v2.file", "auth.v2.key"),
            ("mcp-oauth.v2.file", "mcp-oauth.v2.key"),
        ],
        sqlite_seed_files: &[],
        native_state_paths: &["sessions", "history.json", "logs", "cache"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "kiro",
        host_rel: ".kiro",
        container_suffix: ".kiro",
        config_dir_env_var: None,
        copy_files: &[],
        seed_files: &[],
        copy_dirs: &["agents", "steering", "prompts", "settings"],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["sessions", "logs", "cache"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "qwen",
        host_rel: ".qwen",
        container_suffix: ".qwen",
        config_dir_env_var: None,
        copy_files: &[
            "settings.json",
            "oauth_creds.json",
            "mcp-oauth-tokens.json",
            "QWEN.md",
            "AGENTS.md",
        ],
        seed_files: &[],
        copy_dirs: &[],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["sessions", "tmp", "cache", "history"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "kimi",
        host_rel: ".kimi-code",
        container_suffix: ".kimi-code",
        config_dir_env_var: None,
        copy_files: &["config.toml"],
        seed_files: &[],
        copy_dirs: &["skills"],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["sessions", "session_index.jsonl", "logs", "cache", "agents"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
    BuiltinMount {
        tool_name: "prime-agent",
        host_rel: ".prime/agent",
        container_suffix: ".prime/agent",
        config_dir_env_var: Some("PRIME_AGENT_CODING_AGENT_DIR"),
        copy_files: &["auth.json", "settings.json", "models.json", "AGENTS.md"],
        seed_files: &[],
        copy_dirs: &["skills"],
        preserve_files: &[],
        credential_pairs: &[],
        sqlite_seed_files: &[],
        native_state_paths: &["sessions", "kernel-venv"],
        host_process_markers: &[],
        follow_imports_in: &[],
        retains_native_resume: false,
    },
];

/// The largest file a home-path rewrite or a credential read accepts.
const STORE_FILE_READ_MAX: u64 = 1024 * 1024;

/// The rewrite `mount` applies to its declared files as they are copied into
/// the store.
fn home_rewrite<'a>(mount: &'a AgentConfigMount, home: &'a Path) -> Option<seed::HomeRewrite<'a>> {
    mount
        .rewrite_home_paths
        .as_ref()
        .map(|paths| seed::HomeRewrite {
            paths,
            host_home: home,
            credential: mount.credential.map(Credential::file),
        })
}

/// Whether any string under one of `keys` was rewritten.
fn rewrite_value_home_paths(
    value: &mut serde_json::Value,
    keys: &[String],
    host_home: &str,
) -> bool {
    let mut changed = false;
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if keys.contains(key) {
                    if let serde_json::Value::String(path) = val {
                        if let Some(rest) = path
                            .strip_prefix(host_home)
                            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                        {
                            *path = format!("{CONTAINER_HOME}{rest}");
                            changed = true;
                        }
                    }
                }
                changed |= rewrite_value_home_paths(val, keys, host_home);
            }
        }
        serde_json::Value::Array(values) => {
            for val in values {
                changed |= rewrite_value_home_paths(val, keys, host_home);
            }
        }
        _ => {}
    }
    changed
}

/// Decide whether an incoming credential should overwrite the existing one,
/// based on their declared expiries. Returns `true` if the incoming credential
/// should be written.
fn should_overwrite_credential(
    credential: &Credential,
    existing_content: &str,
    incoming_content: &str,
) -> bool {
    let now = now_ms();
    let existing_exp = credential.expires_at(existing_content, now);
    let incoming_exp = credential.expires_at(incoming_content, now);

    match (existing_exp, incoming_exp) {
        (Some(existing), Some(incoming)) => incoming > existing,
        (Some(_), None) => false,
        _ => true,
    }
}

/// The shared credential file for the store root `sandbox_dir` sits under, or
/// `None` for the legacy single shared store, whose parent is the host config.
fn shared_credential_path(sandbox_dir: &Path, name: &str) -> Option<PathBuf> {
    let root = sandbox_dir.parent()?;
    (root.file_name()? == SANDBOX_PRIVATE_SUBDIR).then(|| root.join(name))
}

/// A credential file as read.
#[derive(Debug, PartialEq, Eq)]
enum CredentialRead {
    /// Missing, empty (the placeholder a runtime leaves under a file mount) or
    /// not a plain file.
    Absent,
    Present(String),
    /// Over [`STORE_FILE_READ_MAX`]. A writer keeps it: it may hold state a
    /// rewrite would discard.
    Oversized,
}

/// Reads a credential file. A plain file that cannot be read is an error, never
/// absent: the caller would take absence as leave to write over it. The store
/// is container-writable, so a link planted there is not followed; the host
/// file is the user's own.
fn read_credential_file(dir: &Path, name: &str, follow: SymlinkPolicy) -> Result<CredentialRead> {
    use std::io::Read;
    let path = dir.join(name);
    let bytes = match follow {
        SymlinkPolicy::Follow => match std::fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(STORE_FILE_READ_MAX + 1)
                    .read_to_end(&mut bytes)
                    .with_context(|| format!("reading {}", path.display()))?;
                Some(bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        },
        SymlinkPolicy::Never => {
            crate::session::read_file_no_follow_capped(dir, Path::new(name), STORE_FILE_READ_MAX)?
        }
    };
    classify_credential_read(&path, bytes)
}

/// Decided on the bytes read from the open file, never on an earlier size
/// check, so a file that grew past the cap in between is still over it.
fn classify_credential_read(path: &Path, bytes: Option<Vec<u8>>) -> Result<CredentialRead> {
    match bytes {
        Some(bytes) if bytes.len() as u64 > STORE_FILE_READ_MAX => {
            tracing::warn!(target: "session.profile", path = %path.display(),
                max = STORE_FILE_READ_MAX, "Credential file is larger than the cap");
            Ok(CredentialRead::Oversized)
        }
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(content) if content.trim().is_empty() => Ok(CredentialRead::Absent),
            Ok(content) => Ok(CredentialRead::Present(content)),
            Err(_) => anyhow::bail!("{} is not UTF-8", path.display()),
        },
        None => match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                anyhow::bail!("{} exists but could not be read", path.display())
            }
            Ok(_) => Ok(CredentialRead::Absent),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CredentialRead::Absent),
            Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
        },
    }
}

/// A candidate that cannot be read, or is over the cap, is skipped; the file it
/// would replace is still the one every sandbox mounts.
fn read_credential_candidate(dir: &Path, name: &str, follow: SymlinkPolicy) -> Option<String> {
    match read_credential_file(dir, name, follow) {
        Ok(CredentialRead::Present(content)) => Some(content),
        Ok(CredentialRead::Absent | CredentialRead::Oversized) => None,
        Err(e) => {
            tracing::warn!(target: "session.profile", "Skipping credential candidate: {}", e);
            None
        }
    }
}

/// Which candidates a fold may put over a credential the shared file holds.
/// The host file and the Keychain only ever seed a file holding none: a token
/// copied from the host is the host's own refresh token, and the first side
/// to refresh would log the other out. A caller that prepares a store applies
/// `CredentialFold::under` with the configured `sandbox.shared_credential`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredentialFold {
    /// A come-up, create or start: a fresher copy left in the store by an
    /// earlier layout, a sandbox chain of its own, replaces what the file
    /// holds.
    Freshest,
    /// Off a come-up: nothing replaces what the file holds.
    SeedOnly,
    /// `sandbox.shared_credential = "separate_login"`: only a login made in
    /// the sandboxes fills the file. No candidate is read, and an absent file is
    /// created empty.
    SeparateLogin,
}

impl CredentialFold {
    /// The fold `mode` leaves. An agent without a shared credential file is unaffected.
    pub(crate) fn under(self, mode: SharedCredentialMode) -> Self {
        match mode {
            SharedCredentialMode::HostSeed => self,
            SharedCredentialMode::SeparateLogin => Self::SeparateLogin,
        }
    }
}

/// Fold the freshest credential into the file every store of this agent
/// mounts. This is a come-up fold rather than a migration because a container
/// built before the file was shared keeps refreshing its store copy while it
/// runs, so which copy is freshest is only known at come-up. That copy is left
/// for such a container; [`place_shadowed_credential_mountpoints`] empties it
/// once a container mounting the shared file exists.
///
/// Candidates are the store's private copy (left by the v027 move or by a
/// login before the file was shared), the host file and the macOS Keychain,
/// the freshest by declared expiry winning among those `fold` admits; see
/// [`CredentialFold`]. Only the winner's
/// credential replaces the file's, so what the agent keeps beside it
/// survives. The file is written in place: a rename would leave every running
/// container's bind mount on the old inode. An absent file is created
/// empty-but-valid so the mount has a source; the agent's login fills it.
/// `needs_shared` is whether the launch authenticates with this file.
fn sync_shared_credential(
    mount: &AgentConfigMount,
    host_dir: &Path,
    sandbox_dir: &Path,
    name: &str,
    fold: CredentialFold,
    needs_shared: bool,
) -> Result<Option<PathBuf>> {
    let Some(credential) = mount.credential else {
        return Ok(None);
    };
    let Some(shared) = shared_credential_path(sandbox_dir, name) else {
        return Ok(None);
    };
    let Some(root) = shared.parent() else {
        return Ok(None);
    };
    std::fs::create_dir_all(root)?;
    let copy = (sandbox_dir, SymlinkPolicy::Never);
    let candidates = credential_candidates(mount, host_dir, copy, name, fold, |service| {
        crate::process::read_keychain_credential(service, STORE_FILE_READ_MAX)
    });

    // The candidates are gathered outside the lock (the Keychain read is a
    // subprocess); the file is read again under it, right before the write,
    // so another come-up or a container's own refresh in between is seen.
    crate::hooks::with_config_lock_policy(&shared, "lock", SymlinkPolicy::Never, || {
        shared_credential_write(credential, &shared, copy, &candidates, fold, needs_shared)?
            .map_or(Ok(()), |content| {
                write_credential_in_place(&shared, &content)
            })
    })
    .map_err(|error| unfolded(error, credential, &shared, copy, fold, needs_shared))?;
    Ok(Some(shared))
}

/// Refuse the come-up [`sync_shared_credential`] would refuse once `store`
/// holds the credential copy now in `source`, whose links staging follows when
/// it is `retired`. Leaves every credential file as it is.
fn check_shared_credential(
    mount: &AgentConfigMount,
    host_dir: &Path,
    store: &Path,
    (source, retired): (&Path, bool),
    fold: CredentialFold,
    needs_shared: bool,
) -> Result<()> {
    let Some(credential) = mount.credential else {
        return Ok(());
    };
    let name = credential.file();
    let Some(shared) = shared_credential_path(store, name) else {
        return Ok(());
    };
    // Staging copies the file a link inside the store names, and no other.
    let carried = retired
        && source
            .join(name)
            .canonicalize()
            .and_then(|file| Ok(file.is_file() && file.starts_with(source.canonicalize()?)))
            .unwrap_or(false);
    let links = if carried {
        SymlinkPolicy::Follow
    } else {
        SymlinkPolicy::Never
    };
    let copy = (source, links);
    if hidden_copy(credential, &shared, copy, fold, needs_shared, None).is_none() {
        return Ok(());
    }
    let candidates = credential_candidates(mount, host_dir, copy, name, fold, |service| {
        crate::process::read_keychain_credential(service, STORE_FILE_READ_MAX)
    });
    let decide = || {
        let write =
            shared_credential_write(credential, &shared, copy, &candidates, fold, needs_shared)?;
        if write.is_some() && shared.is_file() {
            probe_shared_credential(&shared)?;
        }
        Ok(())
    };
    let decided = crate::hooks::with_existing_config_lock_policy(
        &shared,
        "lock",
        SymlinkPolicy::Never,
        |locked| {
            if locked {
                return decide();
            }
            // The sync creates its root and lock first: fail where it could not.
            if let Some(dir) = shared.ancestors().skip(1).find(|dir| dir.exists()) {
                nix::unistd::access(dir, nix::unistd::AccessFlags::W_OK)
                    .with_context(|| format!("creating the lock of {}", shared.display()))?;
            }
            decide()
        },
    );
    match decided.map_err(|error| unfolded(error, credential, &shared, copy, fold, needs_shared)) {
        Err(error) if error.is::<HiddenCredentialCopy>() => Err(error),
        // The sync only warns about any other failure.
        _ => Ok(()),
    }
}

/// [`check_shared_credential`] for the store of `instance_id` under `host`,
/// which has yet to move.
fn check_moving_credential(
    mount: &AgentConfigMount,
    host: &Path,
    instance_id: &str,
    legacy_store: Option<&[crate::session::SandboxStoreTransitionPath]>,
    fold: CredentialFold,
    needs_shared: bool,
) -> Result<()> {
    let Some(credential) = mount.credential else {
        return Ok(());
    };
    let store = host.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
    let source = legacy_store.map_or_else(
        || store.clone(),
        |stored| {
            crate::migrations::v027_isolate_sandbox_stores::moving_file_dir(
                stored,
                mount.tool_name,
                host,
                instance_id,
                credential.file(),
            )
        },
    );
    let app = crate::session::get_app_dir()?;
    let owned = crate::session::anchored_fs::AnchoredDir::open(&source)
        .and_then(|root| {
            crate::migrations::v033_isolate_sandbox_content::owns_content_root(
                &app,
                instance_id,
                &root,
            )
        })
        .unwrap_or(false);
    let source = (source.as_path(), !owned);
    check_shared_credential(mount, host, &store, source, fold, needs_shared)
}

/// Why the next launch could refuse the credential copy a move carries, for a
/// move no launch asked for. What that launch authenticates with is unknown, so
/// it is taken to need the shared file.
pub(crate) fn unlaunched_refusal(
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
    instance_id: &str,
    legacy_store: Option<&[crate::session::SandboxStoreTransitionPath]>,
    config: &super::Config,
) -> Result<Option<String>> {
    let fold = CredentialFold::Freshest.under(config.sandbox.shared_credential);
    for mount in agent_config_mounts()
        .iter()
        .filter(|mount| root.roles.contains(&mount.container_suffix))
    {
        let checked =
            check_moving_credential(mount, &root.host, instance_id, legacy_store, fold, true);
        if let Err(error) = checked {
            let Some((problem, fix, cost)) = refused_seeds(&error) else {
                return Err(error);
            };
            let cost = cost.map_or(String::new(), |cost| format!(" {cost}"));
            return Ok(Some(format!(
                "This session was not moved. {problem} The session and its container are \
                 unchanged. {fix}, then run `aoe migrate` again.{cost}"
            )));
        }
    }
    Ok(None)
}

/// What a come-up writes to the `shared` credential file; `None` keeps it.
///
/// The store's copy may be the only login there is: refuse a come-up that would
/// mount a shared file with no usable credential over it, see [`hidden_copy`].
fn shared_credential_write(
    credential: &Credential,
    shared: &Path,
    copy: (&Path, SymlinkPolicy),
    candidates: &[(String, bool)],
    fold: CredentialFold,
    needs_shared: bool,
) -> Result<Option<String>> {
    let (Some(root), name) = (shared.parent(), credential.file()) else {
        return Ok(None);
    };
    let refusal = |state| hidden_copy(credential, shared, copy, fold, needs_shared, state);
    let existing = match read_credential_file(root, name, SymlinkPolicy::Never)? {
        CredentialRead::Present(content) => Some(content),
        CredentialRead::Absent => None,
        CredentialRead::Oversized => {
            let state = format!("is over the {STORE_FILE_READ_MAX} byte cap");
            if let Some(refusal) = refusal(Some(state)) {
                return Err(refusal.into());
            }
            tracing::warn!(target: "session.profile", path = %shared.display(),
                "Keeping the shared credential: it exceeds the cap");
            return Ok(None);
        }
    };
    let existing_usable = credential.usable(existing.as_deref());
    let mut winner: Option<&str> = None;
    for (candidate, sandbox_chain) in candidates {
        if existing_usable && !(*sandbox_chain && fold == CredentialFold::Freshest) {
            continue;
        }
        let current = winner.or(existing.as_deref());
        if current.is_none_or(|current| should_overwrite_credential(credential, current, candidate))
        {
            winner = Some(candidate);
        }
    }
    let mut unmerged = None;
    let write = match (existing.as_deref(), winner) {
        (None, None) => Some("{}".to_owned()),
        (_, None) => None,
        (existing, Some(winner)) => {
            let merged = credential.merge(existing, winner);
            if merged.len() as u64 > STORE_FILE_READ_MAX {
                tracing::warn!(target: "session.profile", path = %shared.display(),
                    max = STORE_FILE_READ_MAX, "Keeping the shared credential: the merge exceeds the cap");
                unmerged = Some(format!(
                    "has no room for a login under the {STORE_FILE_READ_MAX} byte cap"
                ));
                None
            } else {
                Some(merged)
            }
        }
    };
    if !credential.usable(write.as_deref().or(existing.as_deref())) {
        if let Some(refusal) = refusal(unmerged) {
            return Err(refusal.into());
        }
    }
    Ok(write)
}

/// The refusal for a come-up that needs the shared file, when that file has no
/// usable credential and `copy` holds one, or might: AoE cannot read it.
/// `shared_state` is what keeps a login out of the shared file.
fn hidden_copy(
    credential: &Credential,
    shared: &Path,
    (store, links): (&Path, SymlinkPolicy),
    fold: CredentialFold,
    needs_shared: bool,
    shared_state: Option<String>,
) -> Option<HiddenCredentialCopy> {
    if fold != CredentialFold::Freshest || !needs_shared {
        return None;
    }
    let state = match read_credential_file(store, credential.file(), links) {
        Ok(CredentialRead::Oversized) => CopyState::Oversized,
        Ok(CredentialRead::Present(copy)) if credential.usable(Some(&copy)) => CopyState::Usable,
        Ok(_) => return None,
        Err(error) => CopyState::Unreadable(format!("{error:#}")),
    };
    Some(HiddenCredentialCopy {
        copy: store.join(credential.file()),
        state,
        shared: shared.to_path_buf(),
        shared_state,
    })
}

/// `error` kept the fold from reading or writing the shared file. A file left
/// there without a usable credential is still mounted, so it is a refusal when
/// it would hide the store's copy.
fn unfolded(
    error: anyhow::Error,
    credential: &Credential,
    shared: &Path,
    copy: (&Path, SymlinkPolicy),
    fold: CredentialFold,
    needs_shared: bool,
) -> anyhow::Error {
    if error.is::<HiddenCredentialCopy>() || !shared.is_file() {
        return error;
    }
    let held = shared
        .parent()
        .map(|root| read_credential_file(root, credential.file(), SymlinkPolicy::Never));
    if matches!(held, Some(Ok(CredentialRead::Present(held))) if credential.usable(Some(&held))) {
        return error;
    }
    let state = Some(format!("cannot be used ({error:#})"));
    hidden_copy(credential, shared, copy, fold, needs_shared, state).map_or(error, Into::into)
}

#[derive(Debug)]
enum CopyState {
    Usable,
    Oversized,
    Unreadable(String),
}

/// A store's own credential copy that the mount of a shared file without a
/// usable credential would hide. The copy is never changed.
#[derive(Debug)]
struct HiddenCredentialCopy {
    copy: PathBuf,
    state: CopyState,
    shared: PathBuf,
    /// Why no login can go into the shared file, when it is at fault.
    shared_state: Option<String>,
}

impl std::fmt::Display for HiddenCredentialCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (copy, shared) = (self.copy.display(), self.shared.display());
        let state = match &self.state {
            CopyState::Usable => {
                let state = self.shared_state.as_deref();
                return write!(
                    f,
                    "the shared credential {shared} {}, and mounting it would hide the login in \
                     {copy}; stop the sandboxes that mount the shared file and delete it to seed \
                     it from that copy",
                    state.unwrap_or("holds no usable login")
                );
            }
            CopyState::Oversized => format!("is over the {STORE_FILE_READ_MAX} byte cap"),
            CopyState::Unreadable(error) => format!("cannot be read ({error})"),
        };
        match &self.shared_state {
            None => write!(
                f,
                "{copy} {state} and cannot seed the shared \
                 credential; delete it to seed from the host login, or log in with \
                 `aoe sandbox login` under sandbox.shared_credential = \"separate_login\""
            ),
            Some(shared_state) => write!(
                f,
                "the shared credential {shared} {shared_state}, and the store's copy {copy} \
                 {state}, so this launch has no usable login; delete \
                 both to seed from the host login, or delete {shared} and log in with \
                 `aoe sandbox login` under sandbox.shared_credential = \"separate_login\""
            ),
        }
    }
}

impl std::error::Error for HiddenCredentialCopy {}

/// What is wrong, how to fix it and what that costs, in words for the user, when
/// what a store seeds caused `error`.
pub(crate) fn refused_seeds(error: &anyhow::Error) -> Option<(String, String, Option<String>)> {
    if let Some(shared) = error.downcast_ref::<SharedConfigDir>() {
        return Some((shared.problem(), shared.fix(), Some(shared.cost())));
    }
    let hidden: &HiddenCredentialCopy = error.downcast_ref()?;
    let (copy, shared) = (hidden.copy.display(), hidden.shared.display());
    let state = match hidden.state {
        CopyState::Usable => {
            return Some((
                format!(
                    "AoE could not add its saved login in `{copy}` to the shared login file \
                     `{shared}`, which holds no login AoE can use."
                ),
                "Stop the other sandboxes that use the shared login file and delete that shared \
                 file"
                    .to_owned(),
                Some("Deleting it also removes anything else the sandboxes saved in it.".into()),
            ));
        }
        CopyState::Oversized => "is too large for AoE to read",
        CopyState::Unreadable(_) => "cannot be read by AoE",
    };
    let (problem, fix) = if hidden.shared_state.is_none() {
        (
            format!("Its saved login file `{copy}` {state}, and there is no usable shared login."),
            "Delete that file",
        )
    } else {
        (
            format!(
                "Its saved login file `{copy}` {state}, and the shared login file `{shared}` is \
                 not usable."
            ),
            "Delete both files",
        )
    };
    let fix = match hidden.state {
        CopyState::Unreadable(_) => format!(
            "Make the saved login file readable, or {}",
            fix.to_lowercase()
        ),
        _ => fix.to_owned(),
    };
    Some((problem, fix, None))
}

/// Each candidate `fold` lets [`sync_shared_credential`] read, with whether it
/// is a sandbox chain of its own.
fn credential_candidates(
    mount: &AgentConfigMount,
    host_dir: &Path,
    (sandbox_dir, links): (&Path, SymlinkPolicy),
    name: &str,
    fold: CredentialFold,
    read_keychain: impl FnOnce(&str) -> Result<Option<String>>,
) -> Vec<(String, bool)> {
    let mut candidates = Vec::new();
    if fold == CredentialFold::SeparateLogin {
        return candidates;
    }
    candidates.extend(read_credential_candidate(sandbox_dir, name, links).map(|c| (c, true)));
    candidates.extend(
        read_credential_candidate(host_dir, name, SymlinkPolicy::Follow).map(|c| (c, false)),
    );
    if let Some(service) = mount
        .credential
        .filter(|credential| credential.file() == name)
        .and_then(Credential::keychain_service)
    {
        match read_keychain(service) {
            Ok(content) => candidates.extend(content.map(|c| (c, false))),
            Err(e) => tracing::warn!(target: "session.profile",
                "Failed to read keychain credential for {}: {}", mount.host_rel, e),
        }
    }
    candidates
}

/// Place the mountpoint each store needs for the shared credential file
/// mounted over it, and empty the store's own copy once the shared file holds
/// it.
///
/// The mount is a file nested inside the store's directory mount, so a runtime
/// asked to create the mountpoint resolves it through that mount and lands on
/// the host store, outside the container's rootfs. Docker Desktop refuses it
/// there with `create mountpoint for ... is outside of rootfs` yet leaves the
/// file behind, which is why a store without it failed every first create and
/// worked on the retry (#3845, upstream docker/for-mac#7853). Placing the
/// file ourselves is what makes the first create work, and keeps the runtime
/// from having to create a mountpoint through a bind mount at all.
///
/// Empty rather than carrying the copy's old content: [`read_credential_file`]
/// reads an empty file as no credential, so a copy [`sync_shared_credential`]
/// already folded in cannot come back as a candidate. Runs before every create
/// and start, since the runtime needs the mountpoint each time it applies the
/// mounts. Only the launch's planned stores may be changed; a user directory
/// with the same `sandbox-v2/<id>` shape is not a managed store.
pub(crate) fn place_shadowed_credential_mountpoints(
    config: &ContainerConfig,
    planned: &[crate::migrations::v033_isolate_sandbox_content::ContentRoot],
) {
    let volume_at = |target: &Path| {
        config
            .volumes
            .iter()
            .rev()
            .find(|volume| Path::new(&volume.container_path) == target)
    };
    for container_path in &config.shared_credential_mounts {
        let path = Path::new(container_path);
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            continue;
        };
        let (Some(shared), Some(store)) = (volume_at(path), volume_at(dir)) else {
            continue;
        };
        // A user entry at the config path replaces AoE's store, and the file
        // under it is the user's login.
        let store_dir = Path::new(&store.host_path);
        let planned_store = |path: &Path| planned.iter().any(|root| root.path == path);
        if !planned_store(store_dir)
            && !store_dir
                .canonicalize()
                .is_ok_and(|path| planned_store(&path))
        {
            continue;
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(managed) = shared_credential_path(store_dir, name) else {
            continue;
        };
        let Some(root) = managed.parent() else {
            continue;
        };
        let copy = store_dir.join(name);
        // Another file bound over the copy needs the mountpoint too, and keeps it.
        let folded = Path::new(&shared.host_path) == managed
            && shadowed_copy_is_folded(root, store_dir, name);
        if let Err(e) = place_credential_mountpoint(&copy, folded) {
            tracing::warn!(target: "session.profile",
                "Failed to place credential mountpoint {}: {}", copy.display(), e);
        }
    }
}

/// Whether the shared file holds a credential at least as fresh as the store's
/// own copy, so the copy can be emptied. Read now rather than remembered from
/// the fold: a fold that failed, or a copy it could not read, leaves the copy
/// the only chain there is, and a plain file already serves as the
/// mountpoint. Either side that cannot be read keeps the copy.
fn shadowed_copy_is_folded(shared_root: &Path, store: &Path, name: &str) -> bool {
    let Some(credential) = credential_for_file(name) else {
        return false;
    };
    let shared = read_credential_file(shared_root, name, SymlinkPolicy::Never);
    let copy = read_credential_file(store, name, SymlinkPolicy::Never);
    match (shared, copy) {
        (Ok(CredentialRead::Present(shared)), Ok(CredentialRead::Present(copy))) => {
            !should_overwrite_credential(credential, &shared, &copy)
        }
        // A side that is absent, over the cap or unreadable keeps the copy.
        _ => false,
    }
}

/// The credential of the agent whose shared credential file is called `name`.
fn credential_for_file(name: &str) -> Option<&'static Credential> {
    agent_config_mounts()
        .iter()
        .filter_map(|mount| mount.credential)
        .find(|credential| credential.file() == name)
}

/// A plain file at `path` for the runtime to mount over, emptied when
/// `replace` and left as it is otherwise. The store is container-writable and
/// a runtime that got as far as making a directory there leaves one, so
/// anything but a plain file is replaced rather than mounted through.
fn place_credential_mountpoint(path: &Path, replace: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && (!replace || metadata.len() == 0) => return Ok(()),
        Ok(metadata) => {
            if metadata.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            }
            .with_context(|| format!("removing {}", path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map(|_| ())
        .with_context(|| format!("creating {}", path.display()))
}

/// Write in place, never rename: containers bind-mount this inode. The new
/// content lands before the old tail is cut, so a concurrent reader never
/// sees an empty file.
fn write_credential_in_place(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    let mut file = open_shared_credential(path)?;
    file.write_all(content.as_bytes())
        .and_then(|()| file.set_len(content.len() as u64))
        .with_context(|| format!("writing shared credential {}", path.display()))
}

fn open_shared_credential(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening shared credential {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Fail where [`open_shared_credential`] would on the file at `path`, changing
/// neither it nor its mode.
fn probe_shared_credential(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let owner = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .and_then(|file| file.metadata())
        .with_context(|| format!("opening shared credential {}", path.display()))?
        .uid();
    // Only the owner, or root, may set the mode the write sets.
    let euid = nix::unistd::geteuid();
    anyhow::ensure!(
        euid.is_root() || owner == euid.as_raw(),
        "{} belongs to another user",
        path.display()
    );
    Ok(())
}

/// Return a sandbox config path. A supplied instance ID creates the physically
/// isolated store mounted into that pane; no live conversation store is shared.
fn sandbox_dir_for(
    mount: &AgentConfigMount,
    home: &Path,
    instance_id: Option<&str>,
) -> Result<PathBuf> {
    let sandbox_dir = home.join(&mount.host_rel).join(SANDBOX_SUBDIR);
    let Some(instance_id) = instance_id else {
        return Ok(sandbox_dir);
    };
    crate::session::validate_instance_id(instance_id).map_err(|e| {
        anyhow::anyhow!(
            "refusing to use sandbox config for unsafe AOE_INSTANCE_ID {instance_id:?}: {e}"
        )
    })?;
    Ok(home
        .join(&mount.host_rel)
        .join(SANDBOX_PRIVATE_SUBDIR)
        .join(instance_id))
}
pub fn sandbox_store_dir(
    tool: &str,
    home: &Path,
    declared_config_dir: Option<&Path>,
    instance_id: &str,
) -> Result<Option<PathBuf>> {
    crate::session::validate_instance_id(instance_id)?;
    let Some(mount) = agent_config_mounts()
        .iter()
        .find(|mount| mount.tool_name == tool)
    else {
        return Ok(None);
    };
    Ok(Some(if let Some(dir) = declared_config_dir {
        dir.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id)
    } else {
        home.join(&mount.host_rel)
            .join(SANDBOX_PRIVATE_SUBDIR)
            .join(instance_id)
    }))
}

/// Legacy shared store and new instance-private store pairs for one agent.
/// Multiple entries matter for agents such as OpenCode that mount config and
/// data directories separately. Identical declared roots are deduplicated.
pub(crate) fn sandbox_store_migration_paths(
    tool: &str,
    home: &Path,
    declared_config_dir: Option<&Path>,
    instance_id: &str,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    crate::session::validate_instance_id(instance_id)?;
    let mut paths = Vec::new();
    for mount in agent_config_mounts()
        .iter()
        .filter(|mount| mount.tool_name == tool)
    {
        let shared = declared_config_dir
            .map(|dir| dir.join(SANDBOX_SUBDIR))
            .unwrap_or_else(|| home.join(&mount.host_rel).join(SANDBOX_SUBDIR));
        let private = declared_config_dir
            .map(|dir| dir.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id))
            .unwrap_or_else(|| {
                home.join(&mount.host_rel)
                    .join(SANDBOX_PRIVATE_SUBDIR)
                    .join(instance_id)
            });
        if !paths
            .iter()
            .any(|pair| pair == &(shared.clone(), private.clone()))
        {
            paths.push((shared, private));
        }
    }
    Ok(paths)
}

/// Every private store root an agent can own: one per config mount, or the
/// single declared root when the profile points the agent elsewhere. This is
/// the directory whose children are per-instance stores.
pub(crate) fn sandbox_store_roots(
    tool: &str,
    home: &Path,
    declared_config_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for mount in agent_config_mounts()
        .iter()
        .filter(|mount| mount.tool_name == tool)
    {
        let root = declared_config_dir
            .map(|dir| dir.join(SANDBOX_PRIVATE_SUBDIR))
            .unwrap_or_else(|| home.join(&mount.host_rel).join(SANDBOX_PRIVATE_SUBDIR));
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Every private store one instance owns. [`sandbox_store_dir`] answers for
/// the mount an agent launches from; reclaiming has to reach the rest too,
/// since agents such as OpenCode mount config and data separately.
pub(crate) fn sandbox_store_dirs(
    tool: &str,
    home: &Path,
    declared_config_dir: Option<&Path>,
    instance_id: &str,
) -> Result<Vec<PathBuf>> {
    crate::session::validate_instance_id(instance_id)?;
    Ok(sandbox_store_roots(tool, home, declared_config_dir)
        .into_iter()
        .map(|root| root.join(instance_id))
        .collect())
}

pub fn sandbox_content_roots(
    tool: &str,
    command: Option<&str>,
    session: &super::SessionConfig,
    home: &Path,
    instance: &str,
) -> Result<Vec<crate::migrations::v033_isolate_sandbox_content::ContentRoot>> {
    use crate::migrations::v033_isolate_sandbox_content::{canonical_expected_path, ContentRoot};
    crate::session::validate_instance_id(instance)?;
    let Some(agent) = resolve_active_agent(tool, command, session) else {
        return Ok(Vec::new());
    };
    let declared = session.agent_config_dir_for(tool, home);
    let mut roots: Vec<ContentRoot> = Vec::new();
    for mount in agent_config_mounts()
        .iter()
        .filter(|mount| mount.tool_name == agent.name)
    {
        let host = canonical_expected_path(
            &declared
                .clone()
                .unwrap_or_else(|| home.join(&mount.host_rel)),
        )?;
        let path = canonical_expected_path(&host.join(SANDBOX_PRIVATE_SUBDIR))?.join(instance);
        if let Some(root) = roots.iter_mut().find(|root| root.path == path) {
            root.roles.push(mount.container_suffix.to_owned());
        } else {
            roots.push(ContentRoot {
                path,
                host,
                roles: vec![mount.container_suffix.to_owned()],
            });
        }
    }
    roots.sort_by(|left, right| left.path.cmp(&right.path));
    for root in &mut roots {
        root.roles.sort();
        root.roles.dedup();
    }
    Ok(roots)
}

/// Every role of a root's own agent, only while planning a transition. Capture
/// and admission checks retain their small, requested role subsets. Another
/// agent on the same host has stores of its own there.
pub(crate) fn expand_content_roles(
    roots: &mut [crate::migrations::v033_isolate_sandbox_content::ContentRoot],
    home: &Path,
    session: &super::SessionConfig,
) -> Result<()> {
    use crate::migrations::v033_isolate_sandbox_content::canonical_expected_path;
    let mut add_tool = |tool: &str| -> Result<()> {
        let Some(agent) = resolve_active_agent(tool, None, session) else {
            return Ok(());
        };
        let declared = session.agent_config_dir_for(tool, home);
        for mount in agent_config_mounts()
            .iter()
            .filter(|mount| mount.tool_name == agent.name)
        {
            let host = canonical_expected_path(
                &declared
                    .clone()
                    .unwrap_or_else(|| home.join(&mount.host_rel)),
            )?;
            for root in roots
                .iter_mut()
                .filter(|root| root.host == host && root_agent(root) == Some(agent.name))
            {
                root.roles.push(mount.container_suffix.to_owned());
            }
        }
        Ok(())
    };
    let declared = session.agent_config_dir.keys().map(String::as_str);
    let tools: BTreeSet<_> = agent_config_mount_tools()
        .into_iter()
        .chain(declared)
        .collect();
    for tool in tools {
        add_tool(tool)?;
    }
    for root in roots {
        root.roles.sort();
        root.roles.dedup();
    }
    Ok(())
}

pub(crate) fn content_role_agent(role: &str) -> Option<&'static str> {
    agent_config_mounts()
        .iter()
        .find(|mount| mount.container_suffix == role)
        .map(|mount| mount.tool_name)
}

/// The agent a content root was resolved for.
pub(crate) fn root_agent(
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
) -> Option<&'static str> {
    root.roles.iter().find_map(|role| content_role_agent(role))
}

/// A session was launched with an agent whose store in this session already
/// belongs to another one.
#[derive(Debug, thiserror::Error)]
#[error("{} {}. {}", self.problem(), self.fix(), self.cost())]
pub(crate) struct SharedConfigDir {
    pub(crate) folder: PathBuf,
    /// Several when nothing recorded which of them ran.
    pub(crate) earlier: Vec<&'static str>,
    pub(crate) launched: &'static str,
    pub(crate) tool: String,
}

impl SharedConfigDir {
    /// Whether the launched agent's own name is what runs it here.
    fn runs_by_name(&self) -> bool {
        crate::agents::native_definition(&self.tool).is_some_and(|own| own.name == self.launched)
    }

    /// The name `session.agent_config_dir` knows the launched agent by.
    fn configured(&self) -> String {
        if self.runs_by_name() {
            agent_display_name(self.launched).to_owned()
        } else {
            format!("`{}`", self.tool)
        }
    }

    fn problem(&self) -> String {
        let mut launched = agent_display_name(self.launched).to_owned();
        if !self.runs_by_name() {
            launched = format!("{launched} (`{}`)", self.tool);
        }
        let earlier: Vec<_> = self
            .earlier
            .iter()
            .copied()
            .map(agent_display_name)
            .collect();
        let reason = match earlier.as_slice() {
            [one] => format!("the session keeps {one}'s files there"),
            several => format!(
                "an earlier version of AoE set it up for {} and did not record which one ran",
                several.join(" and ")
            ),
        };
        format!(
            "{launched} cannot use the folder `{}` in this session, because {reason}.",
            self.folder.display(),
        )
    }

    fn fix(&self) -> String {
        format!(
            "Give {} its own folder in `session.agent_config_dir`",
            self.configured()
        )
    }

    fn cost(&self) -> String {
        format!(
            "Changing that setting moves every sandbox session that uses it, and each leaves its \
             earlier conversation behind. AoE keeps the old files. To avoid this, leave the setting \
             as it is and start a new session for {agent}.",
            agent = self.configured(),
        )
    }

    /// Why a move of the session's store, which no launch asked for, stops.
    pub(crate) fn not_moved(&self) -> String {
        format!(
            "This session was not moved. {} The session and its container are unchanged. {}, \
             then run `aoe migrate` again. {}",
            self.problem(),
            self.fix(),
            self.cost()
        )
    }
}

fn agent_display_name(name: &'static str) -> &'static str {
    crate::agents::get_agent(name).map_or(name, |agent| agent.display_name)
}

/// The rows that seed `root`: a role takes the first of `declarations` launching
/// its agent, else the declaration its agent would launch with.
pub(crate) fn content_rows(
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
    declarations: &[&LaunchDeclaration],
    session: &super::SessionConfig,
) -> ContentRows {
    let row_of = |declaration: &LaunchDeclaration, role: &str| {
        let command = declaration.command.as_deref();
        let agent = resolve_active_agent(&declaration.tool, command, session)?;
        let rows = declaration.rows();
        let mut own = rows.iter().filter(|row| row.tool_name == agent.name);
        own.find(|row| row.container_suffix == role).cloned()
    };
    let rows = root.roles.iter().filter_map(|role| {
        let launched = declarations.iter().find_map(|entry| row_of(entry, role));
        launched.or_else(|| {
            let agent = content_role_agent(role)?;
            row_of(&LaunchDeclaration::resolve(agent, None, session), role)
        })
    });
    ContentRows(rows.collect())
}

/// The rows [`content_rows`] selected for one root.
pub(crate) struct ContentRows(Vec<AgentConfigMount>);

/// v027 copied shared stores for most agents, including sandbox-only dirs.
/// Codex was already private; Claude and OpenCode keep their existing carry.
fn carried_state(mount: &AgentConfigMount) -> &'static [&'static str] {
    match (mount.tool_name, mount.container_suffix.as_str()) {
        ("claude", ".claude") => &["projects"],
        ("opencode", ".local/share/opencode") => {
            &["opencode.db", "opencode.db-wal", "opencode.db-shm"]
        }
        ("codex", ".codex") => &["sessions", "archived_sessions"],
        _ => &[],
    }
}

/// Only these carried formats retain an established native resume path.
pub(crate) fn agent_retains_native_resume(agent: &str) -> bool {
    agent_config_mounts()
        .iter()
        .any(|mount| mount.tool_name == agent && mount.retains_native_resume)
}

pub(crate) fn retry_source_change<T>(seed: impl FnMut() -> Result<T>) -> Result<T> {
    seed::retry_source_change(seed)
}

pub(crate) fn source_changed(error: &anyhow::Error) -> bool {
    seed::source_changed(error)
}

enum ContentSeedMode {
    Fresh,
    StoppedOriginal,
    OwnedExtension,
}

pub(crate) fn seed_content_stage(
    rows: Option<&ContentRows>,
    input: &crate::migrations::v033_isolate_sandbox_content::ContentSeed<'_>,
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
    destination: &Path,
    home: &Path,
    session: &super::SessionConfig,
    workspace: &Path,
) -> Result<BTreeSet<String>> {
    seed_content_roles(
        rows,
        input.path(),
        root,
        destination,
        home,
        session,
        workspace,
        Some(input),
    )
}

/// Add only absent configuration for newly required roles. This does not
/// construct a fresh-stage capability or replace an owned native store.
pub(crate) fn extend_owned_content(
    rows: Option<&ContentRows>,
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
    home: &Path,
    session: &super::SessionConfig,
    workspace: &Path,
) -> Result<()> {
    seed_content_roles(
        rows, &root.host, root, &root.path, home, session, workspace, None,
    )
    .map(|_| ())
}

/// The bytes to publish when a JSON seed default meets a file carried forward
/// from a retired original: the default's keys win, the carried file's other
/// keys stay. `None` when the file is absent or either side is not a JSON
/// object, so the caller keeps the seed-once publish.
fn merged_json_seed(
    output: &crate::session::anchored_fs::AnchoredDir,
    path: &Path,
    default: &str,
) -> Result<Option<Vec<u8>>> {
    let Some(existing) = output.read_regular(path, 8 << 20)? else {
        return Ok(None);
    };
    let (Ok(serde_json::Value::Object(mut carried)), Ok(serde_json::Value::Object(seed))) = (
        serde_json::from_slice::<serde_json::Value>(&existing),
        serde_json::from_str::<serde_json::Value>(default),
    ) else {
        return Ok(None);
    };
    for (key, value) in seed {
        carried.insert(key, value);
    }
    Ok(Some(serde_json::to_vec(&serde_json::Value::Object(
        carried,
    ))?))
}

/// Seed `root`'s roles with `rows`, so a takeover's lists and rewrite apply
/// before that launch finds the store already seeded. A stopped original has
/// none and keeps the bundled carry rules: a takeover's narrower host lists
/// must not drop content the store already holds.
#[expect(
    clippy::too_many_arguments,
    reason = "seeding keeps the selected rows with the store and session context"
)]
fn seed_content_roles(
    rows: Option<&ContentRows>,
    source: &Path,
    root: &crate::migrations::v033_isolate_sandbox_content::ContentRoot,
    destination: &Path,
    home: &Path,
    session: &super::SessionConfig,
    workspace: &Path,
    input: Option<&crate::migrations::v033_isolate_sandbox_content::ContentSeed<'_>>,
) -> Result<BTreeSet<String>> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match input {
        Some(input) if input.is_stopped_original() => ContentSeedMode::StoppedOriginal,
        Some(_) => ContentSeedMode::Fresh,
        None => ContentSeedMode::OwnedExtension,
    };
    let mounts = rows
        .map_or(agent_config_mounts(), |rows| &rows.0)
        .iter()
        .filter(|mount| root.roles.contains(&mount.container_suffix));
    let output = crate::session::anchored_fs::AnchoredDir::open(destination)?;
    let mut carried = BTreeSet::new();
    for mount in mounts {
        if source.exists() {
            let mut seed = || -> Result<()> {
                let mut boundary =
                    NativeStateBoundary::new(source, mount, home, session, destination)?;
                let stopped = matches!(mode, ContentSeedMode::StoppedOriginal);
                let mut files: Vec<&str> = mount.copy_files.iter().map(String::as_str).collect();
                if stopped {
                    boundary = boundary.for_stopped_original(&root.host, mount)?;
                    files.extend(mount.home_seed_files.iter().map(|(name, _)| *name));
                    files.extend(mount.credential.map(Credential::file));
                }
                let preserve: Vec<&str> = if matches!(mode, ContentSeedMode::OwnedExtension) {
                    files.clone()
                } else {
                    mount.preserve_files.iter().map(String::as_str).collect()
                };
                let directories: Vec<&str> = mount.copy_dirs.iter().map(String::as_str).collect();
                sync_agent_config(
                    source,
                    destination,
                    &files,
                    mount.seed_files,
                    &directories,
                    &preserve,
                    &boundary,
                    home_rewrite(mount, home).as_ref(),
                )?;
                seed::seed_credential_pairs(
                    source,
                    destination,
                    mount.credential_pairs,
                    &boundary,
                )?;
                seed::seed_sqlite_files(source, destination, mount.sqlite_seed_files, &boundary)?;
                seed::seed_configured_resources(
                    mount,
                    source,
                    destination,
                    home,
                    workspace,
                    &boundary,
                )?;
                if stopped {
                    seed::carry_sandbox_state(
                        source,
                        destination,
                        carried_state(mount),
                        &boundary,
                    )?;
                    let capability = input.context("stopped original lacks seed capability")?;
                    carried.extend(seed::carry_selected_sandbox_state(
                        source,
                        destination,
                        mount,
                        capability.resumes(),
                        capability.container_workdir(),
                        &boundary,
                    )?);
                }
                boundary.validate_source()?;
                Ok(())
            };
            if matches!(mode, ContentSeedMode::OwnedExtension) {
                seed::retry_source_change(&mut seed)?;
            } else {
                seed()?;
            }
        }
        for &(name, content) in mount.seed_files.iter().chain(&mount.home_seed_files) {
            let path = Path::new(name);
            output.create_child(path.parent().unwrap_or(Path::new("")))?;
            // A retired original is carried forward with its old `.claude.json`,
            // whose `hasCompletedOnboarding` main may have written false; left as
            // is it strands the sandbox on the login picker. A JSON seed default
            // therefore enforces its own keys over a carried file, the default
            // winning for its keys while the file's other keys stay. A non-JSON
            // default or an absent file keeps the seed-once publish.
            if let Some(merged) = merged_json_seed(&output, path, content)? {
                output.publish_file(
                    path,
                    &mut merged.as_slice(),
                    std::fs::Permissions::from_mode(0o600),
                    true,
                    None,
                )?;
            } else {
                output.publish_file(
                    path,
                    &mut content.as_bytes(),
                    std::fs::Permissions::from_mode(0o600),
                    false,
                    None,
                )?;
            }
        }
    }
    output.sync()?;
    Ok(carried)
}

/// The host config mount root and the paths it seeds for `tool`, when the tool
/// has a config mount.
pub(crate) fn sandbox_config_mount(
    tool: &str,
    session_config: &super::SessionConfig,
) -> Option<(PathBuf, Vec<String>, Vec<String>)> {
    let agent = resolve_active_agent(tool, None, session_config)?;
    let plugin_agent = declared_sandbox_agent(tool, None, session_config);
    let mounts = launch_config_mounts(plugin_agent.as_ref().map(|agent| agent.contribution()));
    let mount = mounts.iter().find(|mount| mount.tool_name == agent.name)?;
    let home = dirs::home_dir()?;
    let host_root = session_config
        .agent_config_dir_for(tool, &home)
        .unwrap_or_else(|| home.join(&mount.host_rel));
    Some((host_root, mount.copy_files.clone(), mount.copy_dirs.clone()))
}

/// Tool names with a config mount, deduplicated in table order.
pub(crate) fn agent_config_mount_tools() -> Vec<&'static str> {
    let mut tools: Vec<&'static str> = Vec::new();
    for mount in agent_config_mounts() {
        if !tools.contains(&mount.tool_name) {
            tools.push(mount.tool_name);
        }
    }
    tools
}

/// Seed a newly isolated Codex home from the legacy shared sandbox only for the
/// credential that prior AoE versions migrated there. SQLite state is deliberately
/// not copied: it is process-local and is the source of the single-instance lock.
fn seed_legacy_codex_auth(sandbox_dir: &Path, home: &Path) {
    let auth = sandbox_dir.join("auth.json");
    let legacy_auth = home.join(".codex").join(SANDBOX_SUBDIR).join("auth.json");
    if auth.exists() || !legacy_auth.is_file() {
        return;
    }

    if let Err(e) = std::fs::copy(&legacy_auth, &auth) {
        tracing::warn!(target: "session.profile",
            "Failed to seed isolated Codex auth from {} to {}: {}",
            legacy_auth.display(), auth.display(), e
        );
    }
}

/// Sync a single agent's host config into its sandbox directory.
/// Handles config file sync, keychain credential extraction, and home-level seed files.
#[expect(
    clippy::too_many_arguments,
    reason = "sandbox preparation keeps the native host, store, credential and workspace context together"
)]
fn prepare_sandbox_dir(
    mount: &AgentConfigMount,
    home: &Path,
    instance_id: Option<&str>,
    fold: CredentialFold,
    needs_shared: bool,
    auto_propagate: bool,
    session_config: &super::SessionConfig,
    workspace: &Path,
) -> Result<PathBuf> {
    let host_dir = home.join(&mount.host_rel);
    let sandbox_dir = sandbox_dir_for(mount, home, instance_id)?;
    prepare_sandbox_dir_from(
        mount,
        host_dir,
        sandbox_dir,
        home,
        fold,
        needs_shared,
        auto_propagate,
        session_config,
        workspace,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "sandbox preparation keeps the native host, store, credential and workspace context together"
)]
fn prepare_sandbox_dir_from(
    mount: &AgentConfigMount,
    host_dir: PathBuf,
    sandbox_dir: PathBuf,
    home: &Path,
    fold: CredentialFold,
    needs_shared: bool,
    auto_propagate: bool,
    session_config: &super::SessionConfig,
    workspace: &Path,
) -> Result<PathBuf> {
    let _admission = crate::migrations::v033_isolate_sandbox_content::guard_preparation(
        &host_dir,
        &sandbox_dir,
        &mount.container_suffix,
    )?;
    seed_sandbox_dir_from(
        mount,
        host_dir,
        sandbox_dir,
        home,
        fold,
        needs_shared,
        auto_propagate,
        session_config,
        workspace,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "sandbox preparation keeps the native host, store, credential and workspace context together"
)]
fn seed_sandbox_dir_from(
    mount: &AgentConfigMount,
    host_dir: PathBuf,
    sandbox_dir: PathBuf,
    home: &Path,
    fold: CredentialFold,
    needs_shared: bool,
    auto_propagate: bool,
    session_config: &super::SessionConfig,
    workspace: &Path,
) -> Result<PathBuf> {
    std::fs::create_dir_all(&sandbox_dir)?;

    if host_dir.exists() {
        // Codex writes `trusted_hash` into `[hooks.state]` of the sandbox
        // copy of `config.toml` when the user accepts a hook hash inside
        // the container; that copy is overwritten on each
        // `sync_agent_config` from the host. Snapshot here and restore
        // after the sync so accepted hashes survive the host-to-sandbox
        // refresh (the sandbox value wins by design, since trust is local
        // to the container). The codex config lock is released between
        // snapshot and restore; the sandbox path is process-private, so
        // no concurrent writer is expected.
        let preserved_codex_state = if agent_format_is_codex_json(mount.tool_name) {
            let sandbox_config = sandbox_dir.join("config.toml");
            crate::hooks::snapshot_codex_hooks_state(&sandbox_config)
                .inspect_err(|e| {
                    tracing::warn!(target: "session.profile",
                        "Failed to snapshot Codex [hooks.state] from {}: {}",
                        sandbox_config.display(),
                        e
                    );
                })
                .ok()
                .flatten()
        } else {
            None
        };

        seed::retry_source_change(|| {
            let boundary =
                NativeStateBoundary::new(&host_dir, mount, home, session_config, &sandbox_dir)?;
            sync_agent_config(
                &host_dir,
                &sandbox_dir,
                &mount
                    .copy_files
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                mount.seed_files,
                &mount
                    .copy_dirs
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                &mount
                    .preserve_files
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                &boundary,
                home_rewrite(mount, home).as_ref(),
            )?;
            seed::seed_credential_pairs(
                &host_dir,
                &sandbox_dir,
                mount.credential_pairs,
                &boundary,
            )?;
            seed::seed_sqlite_files(&host_dir, &sandbox_dir, mount.sqlite_seed_files, &boundary)?;
            seed::seed_configured_resources(
                mount,
                &host_dir,
                &sandbox_dir,
                home,
                workspace,
                &boundary,
            )?;
            boundary.validate_source()?;
            Ok(())
        })?;

        if mount.tool_name == "codex" {
            seed_legacy_codex_auth(&sandbox_dir, home);
        }

        if let Some(state) = preserved_codex_state {
            let sandbox_config = sandbox_dir.join("config.toml");
            if !sandbox_config.exists() {
                tracing::warn!(target: "session.profile",
                    "Codex [hooks.state] snapshotted but sandbox config.toml absent after sync at {}; trust block dropped",
                    sandbox_config.display()
                );
            } else if let Err(e) = crate::hooks::restore_codex_hooks_state(&sandbox_config, state) {
                tracing::warn!(target: "session.profile",
                    "Failed to restore Codex [hooks.state] in {}: {}",
                    sandbox_config.display(),
                    e
                );
            }
        }
    } else {
        std::fs::create_dir_all(&sandbox_dir)?;
    }

    let mut refusal = None;
    if let Some(name) = mount.credential.map(Credential::file) {
        match sync_shared_credential(mount, &host_dir, &sandbox_dir, name, fold, needs_shared) {
            Err(e) if e.is::<HiddenCredentialCopy>() => refusal = Some(e),
            Err(e) => tracing::warn!(target: "session.profile",
                "Failed to sync shared credential {} for {}: {}", name, mount.host_rel, e),
            Ok(_) => {}
        }
    }

    if !mount.home_seed_files.is_empty() {
        let output = crate::session::anchored_fs::AnchoredDir::open(&sandbox_dir)?;
        for &(filename, content) in &mount.home_seed_files {
            use std::os::unix::fs::PermissionsExt;
            let path = Path::new(filename);
            if output.entry_stat(path)?.is_some() {
                continue;
            }
            output.publish_file(
                path,
                &mut content.as_bytes(),
                std::fs::Permissions::from_mode(0o600),
                false,
                None,
            )?;
        }
    }

    let app_dir = crate::session::get_app_dir().ok();
    if let Some(app_dir) = app_dir {
        sync_managed_skills_into_sandbox(mount, &sandbox_dir, &app_dir, auto_propagate);
    }

    match refusal {
        Some(refusal) => Err(refusal),
        None => Ok(sandbox_dir),
    }
}

/// Reconcile managed skills on every launch; `copy_dirs` imports user skills only once.
/// Only roots within the mirrored agent directory have a sandbox target.
fn sync_managed_skills_into_sandbox(
    mount: &AgentConfigMount,
    sandbox_dir: &Path,
    app_dir: &Path,
    auto_propagate: bool,
) {
    if !auto_propagate {
        return;
    }
    let Some(root) = crate::session::skills_model::primary_root_for_agent(mount.tool_name) else {
        return;
    };
    let Some(suffix) = root.relative_path.strip_prefix(mount.host_rel.as_str()) else {
        tracing::debug!(target: "session.skills",
            agent = mount.tool_name,
            root = root.id,
            "skills root is outside the sandboxed config dir; host only"
        );
        return;
    };
    let target = sandbox_dir.join(suffix.trim_start_matches('/'));
    // Never replaces: a container starting must not overwrite a skill the user
    // put in the sandbox by hand.
    let outcomes = crate::session::skills_model::sync_skills_into(
        &target,
        app_dir,
        root.id,
        &crate::session::skills_model::SyncOptions::default(),
    );
    crate::session::skills_model::log_sync_outcomes(
        &format!("sandbox:{}", mount.tool_name),
        &outcomes,
    );
}

/// Compute volume mount paths for Docker container.
///
/// For bare repo worktrees (worktree inside the repo), mounts the main repo.
/// For sibling worktrees (non-bare layout), mounts the main repo and worktree
/// as separate volumes at paths preserving their relative structure.
/// For non-git paths, mounts the project path directly.
///
/// `project_path_str` is the raw project path string (used as the host mount path in the
/// default case where no worktree is detected).
///
/// Returns (host_mount_path, container_mount_path, working_dir)
/// Where a sandboxed Pi publishes its conversation, inside the container.
///
/// Under the pi config mount rather than the hook base: that bind already
/// exists for every Pi container, so no new mount is needed and an image
/// created by an older AoE keeps working. Docker cannot add a mount to a
/// container that already exists, and reusing one is the normal path.
pub(crate) const PI_SIDECAR_DIR_IN_CONTAINER: &str = "/root/.pi/aoe-session";
pub(crate) const PRIME_AGENT_DIR_IN_CONTAINER: &str = "/root/.prime/agent";

fn install_session_extension_at(root: &Path, rel: &Path) -> Result<()> {
    let source = crate::session::instance::SESSION_IDENTITY_EXTENSION;
    let current = crate::session::read_file_no_follow(root, rel)?;
    if current.as_deref() != Some(source) {
        crate::session::replace_file_no_follow(root, rel, source.as_bytes())?;
    }
    Ok(())
}

/// Write the session-id extension where a sandboxed Pi discovers it.
pub(crate) fn install_pi_sandbox_extension_at(root: &Path) -> Result<()> {
    let rel = Path::new("agent")
        .join("extensions")
        .join("aoe-session-id.js");
    install_session_extension_at(root, &rel)
}

/// Which branch [`compute_volume_paths_with_resolve`] resolved the mounts through.
///
/// Reported rather than re-derived, so a caller acting on the difference between the
/// derived paths and reality reads the resolve that produced *those* paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MountResolve {
    /// The mounts follow from the project's git layout.
    Resolved,
    /// The mounts fell through to `/workspace/{basename}`, which is where a worktree
    /// lands when its linkage is broken (#2414) and its container never mounted those
    /// paths. Also where a plain directory and a repo root legitimately land, but their
    /// workdir never moves, so nothing keys a decision on the difference.
    Fallthrough,
}

pub(crate) fn container_workdir_for(
    project_path: &str,
    pinned: Option<&str>,
    workspace_info: Option<&crate::session::WorkspaceInfo>,
) -> String {
    if let Some(pinned) = pinned {
        return pinned.to_owned();
    }
    let workdir = if let Some(workspace_info) = workspace_info {
        compute_workspace_volume_paths(Path::new(project_path), workspace_info)
            .map(|(_, workdir)| workdir)
    } else {
        compute_volume_paths(Path::new(project_path), project_path).map(|(_, workdir)| workdir)
    };
    workdir.unwrap_or_else(|_| "/workspace".to_string())
}

pub fn compute_volume_paths(
    project_path: &Path,
    project_path_str: &str,
) -> Result<(Vec<VolumeMount>, String)> {
    let (volumes, workspace_path, _) =
        compute_volume_paths_with_resolve(project_path, project_path_str)?;
    Ok((volumes, workspace_path))
}

/// [`compute_volume_paths`] plus the branch it resolved through; see [`MountResolve`].
pub(crate) fn compute_volume_paths_with_resolve(
    project_path: &Path,
    project_path_str: &str,
) -> Result<(Vec<VolumeMount>, String, MountResolve)> {
    // Only look for a main repo when the project path itself has a `.git` entry:
    // a repo has a directory, a worktree a file holding a gitdir pointer. Without
    // the check `Repository::discover` walks up into an unrelated ancestor repo
    // (a dotfile-managed home) and mounts the whole of $HOME into the container.
    if project_path.join(".git").exists() {
        if let Ok(main_repo) = GitWorktree::find_main_repo(project_path) {
            // Canonicalize paths for reliable comparison (handles symlinks like /tmp -> /private/tmp)
            let main_repo_canonical = main_repo
                .canonicalize()
                .unwrap_or_else(|_| main_repo.clone());
            let project_canonical = project_path
                .canonicalize()
                .unwrap_or_else(|_| project_path.to_path_buf());

            // Check if project_path is a worktree (different from the main repo root).
            // Mount enough of the filesystem so the worktree's relative gitdir reference
            // resolves correctly inside the container.
            if main_repo_canonical != project_canonical {
                if project_canonical.starts_with(&main_repo_canonical) {
                    // Worktree is inside the main repo (bare repo layout) --
                    // mounting the main repo is sufficient.
                    let name = main_repo_canonical
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "workspace".to_string());
                    let container_base = format!("/workspace/{}", name);
                    let relative_worktree = project_canonical
                        .strip_prefix(&main_repo_canonical)
                        .map(|p| p.to_path_buf())
                        .unwrap_or_default();
                    let working_dir = if relative_worktree.as_os_str().is_empty() {
                        container_base.clone()
                    } else {
                        format!("{}/{}", container_base, relative_worktree.display())
                    };

                    return Ok((
                        vec![VolumeMount {
                            host_path: main_repo_canonical.to_string_lossy().to_string(),
                            container_path: container_base,
                            read_only: false,
                        }],
                        working_dir,
                        MountResolve::Resolved,
                    ));
                } else {
                    // Worktree is a sibling of the main repo (non-bare layout).
                    // Mount each separately under /workspace/, preserving their
                    // relative path structure from their common ancestor. This
                    // ensures the worktree's .git file (which contains a relative
                    // gitdir path) resolves correctly inside the container.
                    let common = common_ancestor(&main_repo_canonical, &project_canonical);
                    let repo_rel = main_repo_canonical
                        .strip_prefix(&common)
                        .unwrap_or(&main_repo_canonical);
                    let wt_rel = project_canonical
                        .strip_prefix(&common)
                        .unwrap_or(&project_canonical);

                    let repo_container = format!("/workspace/{}", repo_rel.display());
                    let wt_container = format!("/workspace/{}", wt_rel.display());

                    return Ok((
                        vec![
                            VolumeMount {
                                host_path: main_repo_canonical.to_string_lossy().to_string(),
                                container_path: repo_container,
                                read_only: false,
                            },
                            VolumeMount {
                                host_path: project_canonical.to_string_lossy().to_string(),
                                container_path: wt_container.clone(),
                                read_only: false,
                            },
                        ],
                        wt_container,
                        MountResolve::Resolved,
                    ));
                }
            }
        }
    }

    // Default behavior: mount project_path directly
    let dir_name = project_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".to_string());
    let workspace_path = format!("/workspace/{}", dir_name);

    Ok((
        vec![VolumeMount {
            host_path: project_path_str.to_string(),
            container_path: workspace_path.clone(),
            read_only: false,
        }],
        workspace_path,
        MountResolve::Fallthrough,
    ))
}

/// Compute volume mounts for a multi-repo workspace.
///
/// The workspace directory contains worktrees that point back to their main repos
/// via relative paths in `.git` files. We need to mount both the workspace directory
/// AND all main repos so these relative gitdir references resolve inside the container.
///
/// We find the common ancestor of all paths (workspace + main repos) and mount each
/// under `/workspace/` preserving relative structure.
pub(crate) fn compute_workspace_volume_paths(
    workspace_path: &Path,
    ws_info: &crate::session::WorkspaceInfo,
) -> Result<(Vec<VolumeMount>, String)> {
    let workspace_canonical = workspace_path
        .canonicalize()
        .unwrap_or_else(|_| workspace_path.to_path_buf());

    // Collect all unique main repo paths
    let mut main_repo_paths: Vec<PathBuf> = Vec::new();
    for repo in &ws_info.repos {
        let main_path = PathBuf::from(&repo.main_repo_path);
        let canonical = main_path
            .canonicalize()
            .unwrap_or_else(|_| main_path.clone());
        if !main_repo_paths.iter().any(|p| p == &canonical) {
            main_repo_paths.push(canonical);
        }
    }

    // Find common ancestor of workspace dir and all main repos
    let mut common = workspace_canonical.clone();
    for repo_path in &main_repo_paths {
        common = common_ancestor(&common, repo_path);
    }

    // Mount workspace dir
    let ws_rel = workspace_canonical
        .strip_prefix(&common)
        .unwrap_or(&workspace_canonical);
    let ws_container = format!("/workspace/{}", ws_rel.display());

    let mut volumes = vec![VolumeMount {
        host_path: workspace_canonical.to_string_lossy().to_string(),
        container_path: ws_container.clone(),
        read_only: false,
    }];

    // Mount each main repo (needed for .git/worktrees/ references)
    for repo_path in &main_repo_paths {
        let repo_rel = repo_path.strip_prefix(&common).unwrap_or(repo_path);
        let repo_container = format!("/workspace/{}", repo_rel.display());

        // Skip if already covered by the workspace mount
        if repo_path.starts_with(&workspace_canonical) {
            continue;
        }

        volumes.push(VolumeMount {
            host_path: repo_path.to_string_lossy().to_string(),
            container_path: repo_container,
            read_only: false,
        });
    }

    Ok((volumes, ws_container))
}

/// Whether the resolved agent shares credentials across its sandboxes.
pub(crate) fn agent_shares_credential_file(
    session_config: &super::SessionConfig,
    tool: &str,
    command: Option<&str>,
) -> bool {
    resolve_active_agent(tool, command, session_config)
        .is_some_and(|agent| agent_mounts_share_credential_file(agent.name))
}

fn agent_mounts_share_credential_file(agent: &str) -> bool {
    agent_config_mounts()
        .iter()
        .any(|mount| mount.tool_name == agent && mount.credential.is_some())
}

/// Compatibility input for refresh callers: the daemon poller still carries the
/// PR's opt-in flag, while launch/config tests can supply a resolved workspace.
pub trait RefreshContext<'a> {
    fn auto_propagate(&self) -> bool;
    fn workspace(&self) -> &'a Path;
}

impl<'a> RefreshContext<'a> for bool {
    fn auto_propagate(&self) -> bool {
        *self
    }

    fn workspace(&self) -> &'a Path {
        Path::new("/workspace")
    }
}

impl<'a> RefreshContext<'a> for &'a Path {
    fn auto_propagate(&self) -> bool {
        true
    }

    fn workspace(&self) -> &'a Path {
        self
    }
}

impl<'a> RefreshContext<'a> for (bool, &'a Path) {
    fn auto_propagate(&self) -> bool {
        self.0
    }

    fn workspace(&self) -> &'a Path {
        self.1
    }
}

/// Where the sandbox login of one agent lands, resolved for a tool and the command it launches.
#[derive(Debug)]
pub struct LoginTarget {
    pub login: &'static AgentLogin,
    /// The shared credential file every sandbox of the agent mounts.
    pub credential: PathBuf,
    /// Where a sandbox, and the login helper, sees it.
    pub credential_in_container: String,
}

/// The sandbox login of the agent `tool` resolves to under `session` for `command`, or
/// `None` when that agent declares none. The identity is resolved from the profile's
/// settings alone, as the container mount resolves the agent it mounts
/// ([`build_container_config`]): a target the mount would not honour must not be gated on.
fn login_target_in(
    mounts: &[AgentConfigMount],
    session: &super::SessionConfig,
    tool: &str,
    command: Option<&str>,
) -> Option<LoginTarget> {
    let home = dirs::home_dir()?;
    let agent = resolve_active_agent(tool, command, session)?;
    let mount = mounts
        .iter()
        .find(|m| m.tool_name == agent.name && m.login.is_some())?;
    let login = mount.login?;
    let name = login.credential.file();
    let declared = session.agent_config_dir_for(tool, &home);
    let root = sandbox_store_roots(agent.name, &home, declared.as_deref())
        .into_iter()
        .next()?;
    Some(LoginTarget {
        login,
        credential: root.join(name),
        credential_in_container: format!(
            "{}/{name}",
            agent_config_container_path(mount, CONTAINER_HOME, &[])
        ),
    })
}

/// The login target a session of `tool` under `profile` is gated on, for a surface with no
/// session to ask (login, status, cleanup). It resolves as the gate does, through
/// [`login_target_with_command`], so the two cannot drift.
pub fn login_target(profile: &str, tool: &str) -> Option<LoginTarget> {
    login_target_with_command(profile, tool, None)
}

/// The login target of a launch of `tool` under `profile`. `command` is the session's own
/// command for the tool, a per-session override; `None` or empty leaves the launch command
/// to the profile's settings for the tool. The gate and every login surface resolve through this
/// one function.
pub fn login_target_with_command(
    profile: &str,
    tool: &str,
    command: Option<&str>,
) -> Option<LoginTarget> {
    let session = super::profile_config::resolve_config_or_warn(profile).session;
    login_target_with_session(&session, tool, command)
}

/// [`login_target_with_command`] on the profile's `session` settings already resolved, for a
/// caller that resolved them once for many sessions.
pub(crate) fn login_target_with_session(
    session: &super::SessionConfig,
    tool: &str,
    command: Option<&str>,
) -> Option<LoginTarget> {
    let command = command
        .filter(|c| !c.is_empty())
        .map_or_else(|| session.launch_command_for(tool), str::to_string);
    login_target_in(
        agent_config_mounts(),
        session,
        tool,
        Some(command.as_str()).filter(|c| !c.is_empty()),
    )
}

/// The refusal of a launch of `tool` under `profile` that waits on `target`, and so the
/// recovery that releases it: it runs under the launch's profile (`-p`, unless that is the
/// default one the CLI uses anyway), and names the launch's own command (`--command`) only
/// when `--tool` alone reaches another file than `target` and the command is what leads to
/// it. `session_command` is the launch's own command for the tool, if it has one.
pub fn login_required_for(
    profile: &str,
    tool: &str,
    session_command: Option<&str>,
    target: &LoginTarget,
) -> crate::session::SandboxLoginRequired {
    let reaches = |command: Option<&str>| {
        login_target_with_command(profile, tool, command)
            .is_some_and(|t| t.credential == target.credential)
    };
    let command = session_command.filter(|_| !reaches(None) && reaches(session_command));
    crate::session::SandboxLoginRequired {
        tool: tool.to_string(),
        credential: target.credential.clone(),
        profile: Some(profile.to_string()),
        command: command.map(str::to_string),
    }
}

/// The tool a login without `--tool` is for: the profile's default tool when it has a sandbox
/// login, else the only agent that declares one. `None` when neither picks one.
pub fn default_login_tool(profile: &str) -> Option<String> {
    let config = super::profile_config::resolve_config_or_warn(profile);
    if let Some(tool) = config.session.default_tool.as_deref() {
        if login_target(profile, tool).is_some() {
            return Some(tool.to_string());
        }
    }
    let mut capable = login_capable_agents();
    let only = capable.next()?;
    capable.next().is_none().then(|| only.to_string())
}

/// The agents that declare a sandbox login, once each.
pub fn login_capable_agents() -> impl Iterator<Item = &'static str> {
    let mut seen = Vec::new();
    agent_config_mounts()
        .iter()
        .filter(|mount| mount.login.is_some())
        .map(|mount| mount.tool_name)
        .filter(move |name| {
            let new = !seen.contains(name);
            seen.push(name);
            new
        })
}

/// Reads an existing credential under its config lock, creating the lock if necessary.
pub(crate) fn read_shared_credential(path: &Path) -> Result<Option<String>> {
    read_shared_credential_with(path, true)
}

/// The preflight takes an existing lock but never creates one.
pub(crate) fn inspect_shared_credential(path: &Path) -> Result<Option<String>> {
    read_shared_credential_with(path, false)
}

fn read_shared_credential_with(path: &Path, create_lock: bool) -> Result<Option<String>> {
    let (Some(root), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return Ok(None);
    };
    if std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let read = || match read_credential_file(root, name, SymlinkPolicy::Never)? {
        CredentialRead::Present(content) => Ok(Some(content)),
        CredentialRead::Absent => Ok(None),
        CredentialRead::Oversized => anyhow::bail!(
            "{} is over the {STORE_FILE_READ_MAX} byte cap; delete it to log in again",
            path.display()
        ),
    };
    if create_lock {
        crate::hooks::with_config_lock_policy(path, "lock", SymlinkPolicy::Never, read)
    } else {
        crate::hooks::with_existing_config_lock_policy(path, "lock", SymlinkPolicy::Never, |_| {
            read()
        })
    }
}

/// Creates the file as `{}` under its config lock when it holds nothing, the
/// placeholder a come-up writes, so a bind mount of it has an inode to keep.
pub(crate) fn ensure_shared_credential_file(path: &Path) -> Result<()> {
    let (Some(root), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        anyhow::bail!("{} is not a credential file path", path.display());
    };
    crate::hooks::with_config_lock_policy(path, "lock", SymlinkPolicy::Never, || {
        match read_credential_file(root, name, SymlinkPolicy::Never)? {
            CredentialRead::Present(_) => Ok(()),
            CredentialRead::Oversized => {
                tracing::warn!(target: "session.profile", path = %path.display(),
                    "Keeping the shared credential: it exceeds the cap");
                Ok(())
            }
            CredentialRead::Absent => write_credential_in_place(path, "{}"),
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginGate {
    Proceed,
    /// The launch waits for a login the helper can perform.
    LoginRequired,
    /// The launch needs a login the active runtime cannot perform: refused, never held.
    Unsupported,
}

/// Whether a sandbox launch of `login`'s agent may bring it up, needs a login first, or
/// needs one that `runtime` cannot give. The agent's integration decides whether this
/// launch uses the shared credential at all, and only then is the credential read.
pub(crate) fn login_gate(
    mode: SharedCredentialMode,
    runtime: crate::containers::RuntimeKind,
    login: &AgentLogin,
    auth: &LaunchAuth,
    read_shared: impl FnOnce() -> Option<String>,
) -> LoginGate {
    if mode != SharedCredentialMode::SeparateLogin || !login.credential.needs(auth) {
        return LoginGate::Proceed;
    }
    if login.usable(read_shared().as_deref()) {
        LoginGate::Proceed
    } else if crate::session::sandbox_login::helper::supports_runtime(runtime) {
        LoginGate::LoginRequired
    } else {
        LoginGate::Unsupported
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SandboxLoginStatus {
    NotApplicable,
    /// `separate_login` on a runtime that cannot run the login helper.
    Unsupported,
    Needed,
    Ok {
        refresh_expires_at: Option<u64>,
    },
}

/// Whether the separate sandbox login is needed for the sandboxes of `tool` under
/// `profile`: the file a session of that tool is gated on ([`login_target_with_command`]).
/// `command` is the one a session's launch runs for `tool` when it overrides the profile's;
/// `None` is the profile's.
pub fn sandbox_login_status(
    profile: &str,
    tool: &str,
    command: Option<&str>,
) -> SandboxLoginStatus {
    let mode = super::profile_config::resolve_config_or_warn(profile)
        .sandbox
        .shared_credential;
    if mode != SharedCredentialMode::SeparateLogin {
        return SandboxLoginStatus::NotApplicable;
    }
    let Some(target) = login_target_with_command(profile, tool, command) else {
        return SandboxLoginStatus::NotApplicable;
    };
    // The credential is read first: a usable login needs no helper, so the runtime only
    // matters when a login is actually needed, as in [`login_gate`].
    let content = read_shared_credential(&target.credential).unwrap_or_else(|e| {
        tracing::warn!(target: "session.profile", "Failed to read the shared credential of {tool}: {e:#}");
        None
    });
    match target.login.state(content.as_deref()) {
        CredentialState::Usable { refresh_expires_at } => {
            SandboxLoginStatus::Ok { refresh_expires_at }
        }
        CredentialState::Unusable
            if !crate::session::sandbox_login::helper::supports_runtime(
                crate::containers::get_container_runtime().kind,
            ) =>
        {
            SandboxLoginStatus::Unsupported
        }
        CredentialState::Unusable => SandboxLoginStatus::Needed,
    }
}

/// Re-sync the current instance's physically isolated agent config.
pub fn refresh_agent_configs_for_instance<'a>(
    profile_config: &super::Config,
    instance_id: &str,
    tool: &str,
    command: Option<&str>,
    fold: CredentialFold,
    context: impl RefreshContext<'a>,
) {
    refresh_agent_configs_with(
        profile_config,
        instance_id,
        ContainerAgentSelection::new(tool, command),
        fold,
        context,
    );
}

/// [`refresh_agent_configs_for_instance`] with the rows of the launch's
/// pinned declaration.
pub(crate) fn refresh_agent_configs_with<'a>(
    profile_config: &super::Config,
    instance_id: &str,
    selection: ContainerAgentSelection<'_>,
    fold: CredentialFold,
    context: impl RefreshContext<'a>,
) {
    let (tool, command) = (selection.tool, selection.command);
    let auto_propagate = context.auto_propagate();
    let workspace = context.workspace();
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let Some(agent) = resolve_active_agent(tool, command, &profile_config.session) else {
        return;
    };
    let declared = profile_config.session.agent_config_dir_for(tool, &home);
    let fold = fold.under(profile_config.sandbox.shared_credential);
    let mounts = selection.declaration(&profile_config.session).rows();
    for mount in mounts.iter().filter(|mount| mount.tool_name == agent.name) {
        let result = match declared.as_ref() {
            Some(directory) => prepare_sandbox_dir_from(
                mount,
                directory.clone(),
                directory.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id),
                &home,
                fold,
                true,
                auto_propagate,
                &profile_config.session,
                workspace,
            ),
            None => prepare_sandbox_dir(
                mount,
                &home,
                Some(instance_id),
                fold,
                true,
                auto_propagate,
                &profile_config.session,
                workspace,
            ),
        };
        match result {
            Ok(sandbox_dir) => {
                if agent.name == "codex"
                    && profile_config.session.agent_hooks
                    && should_refresh_codex_hooks(mount, &sandbox_dir, &home)
                {
                    refresh_codex_sandbox_hooks(mount, &sandbox_dir, profile_config);
                }
            }
            Err(error) => tracing::warn!(target: "session.profile",
                "Failed to refresh isolated {} config for {}: {:#}",
                agent.name, instance_id, error
            ),
        }
    }
}
fn agent_format_is_codex_json(tool_name: &str) -> bool {
    crate::agents::get_agent(tool_name)
        .and_then(|agent| agent.hook_config.as_ref())
        .is_some_and(|config| config.format == crate::agents::HookFormat::CodexJson)
}

fn should_refresh_codex_hooks(mount: &AgentConfigMount, sandbox_dir: &Path, home: &Path) -> bool {
    if !agent_format_is_codex_json(mount.tool_name) {
        return false;
    }
    let host_hooks = home.join(&mount.host_rel).join("hooks.json");
    let sandbox_hooks = sandbox_dir.join("hooks.json");
    host_hooks.exists() || sandbox_hooks.exists()
}

fn refresh_codex_sandbox_hooks(
    mount: &AgentConfigMount,
    sandbox_dir: &Path,
    profile_config: &super::Config,
) {
    let Some(agent) = crate::agents::get_agent(mount.tool_name) else {
        return;
    };

    let hooks_path = sandbox_dir.join("hooks.json");
    let events = match crate::agents::resolved_hook_events(agent, profile_config) {
        Ok(events) => events,
        Err(e) => {
            tracing::warn!(target: "session.profile",
                "Failed to resolve Codex hooks while refreshing sandbox config {}: {}",
                hooks_path.display(),
                e
            );
            return;
        }
    };
    if let Err(e) = crate::hooks::install_codex_json_hooks(
        &hooks_path,
        &events,
        crate::hooks::HookInstallTarget::Sandbox,
    ) {
        tracing::warn!(target: "session.profile",
            "Failed to refresh Codex hooks in sandbox config {}: {}",
            hooks_path.display(),
            e
        );
    }
}

/// Pre-trust the container workspace in the config `mount`'s agent will read.
///
/// Codex and Gemini stay gated on YOLO mode: their prompts guard approvals the
/// user has already opted out of there, and outside YOLO the prompt is the
/// approval. Claude Code's dialog is not an approval gate but a startup gate,
/// so it blocks a non-YOLO session just as hard and is applied unconditionally.
///
/// `staged` marks a directory AoE writes for one container. A directory named
/// by `session.agent_config_dir` is the user's own, so Gemini takes the
/// per-path entry there rather than the wholesale feature disable, which would
/// outlive the session in a config the user also runs on the host.
fn apply_folder_trust_config(
    mount: &AgentConfigMount,
    sandbox_dir: &Path,
    container_workspace_path: &str,
    is_yolo_mode: bool,
    staged: bool,
) -> Result<()> {
    match (mount.tool_name, mount.host_rel.as_str()) {
        ("codex", ".codex") if is_yolo_mode => crate::hooks::trust_codex_project(
            &sandbox_dir.join("config.toml"),
            container_workspace_path,
            // Bind-mounted into the container, which can plant a link here.
            crate::hooks::SymlinkPolicy::Never,
        ),
        ("gemini", ".gemini") if is_yolo_mode && staged => {
            crate::hooks::disable_gemini_folder_trust(&sandbox_dir.join("settings.json"))
        }
        ("gemini", ".gemini") if is_yolo_mode => crate::hooks::trust_gemini_project(
            &sandbox_dir.join("trustedFolders.json"),
            container_workspace_path,
            // Bind-mounted into the container, which can plant a link here.
            crate::hooks::SymlinkPolicy::Never,
        ),
        // The same host file is bind-mounted at both `$CLAUDE_CONFIG_DIR/.claude.json`
        // (via the config dir) and `~/.claude.json` (via `home_seed_files`), so one
        // write covers whichever path this Claude Code build reads.
        ("claude", ".claude") => crate::hooks::trust_claude_project(
            &sandbox_dir.join(".claude.json"),
            container_workspace_path,
            // Bind-mounted into the container, which can plant a link here.
            crate::hooks::SymlinkPolicy::Never,
        ),
        _ => Ok(()),
    }
}

/// Stages the trust of the `selection`'s declaration, pinned when the launch
/// resolved one, so it is the record its container mounts.
pub(crate) fn ensure_folder_trust_config_for_active_agent(
    selection: ContainerAgentSelection<'_>,
    session_config: &super::SessionConfig,
    instance_id: &str,
    container_workspace_path: &str,
    is_yolo_mode: bool,
) -> Result<()> {
    let (tool, command) = (selection.tool, selection.command);
    let Some(home) = dirs::home_dir() else {
        return Ok(());
    };

    let declaration = selection.declaration(session_config);
    let declared = declaration.agent.as_ref();
    if let Some(trust) = declared.and_then(|declared| declared.contribution().trust.clone()) {
        let applies = crate::hooks::declared_trust_applies_in_sandbox(&trust, is_yolo_mode);
        // A file name declared by an earlier launch stays staged, and a running
        // container may still mount it.
        if let Ok(stage) = crate::hooks::declared_sandbox_dir(instance_id) {
            let home = stage.join("home");
            blank_staged_tree(&home, Some(&home.join(&trust.file))).map_err(|e| {
                e.context(format!(
                    "cannot revoke the staged sandbox trust left under a previous file name for {tool}; refusing to reuse the container; make the files writable or remove the session's container and relaunch"
                ))
            })?;
        }
        let result = crate::hooks::declared_sandbox_dir(instance_id).and_then(|stage| {
            let file = stage.join("home").join(&trust.file);
            if !applies {
                // A record staged by an earlier launch must not outlive it. A running
                // container keeps its file mount on the old inode, so the file is
                // blanked in place rather than unlinked.
                return blank_staged_file(&file);
            }
            std::fs::create_dir_all(file.parent().expect("staged under home"))?;
            // Bind-mounted into the container, which can plant a link here, and kept on
            // one inode, which a reused container may still mount.
            // The sidecar is never mounted. A changed declaration blanks the file first,
            // so the entry an earlier one wrote does not outlive it; the sidecar is
            // written last, so a crash blanks again on the next launch.
            let marker = stage.join("trust-applied.json");
            let applied = serde_json::json!([
                &trust.file,
                &trust.pointer,
                &trust.value,
                container_workspace_path
            ])
            .to_string();
            if std::fs::read_to_string(&marker).ok().as_deref() != Some(applied.as_str()) {
                blank_staged_file(&file)?;
            }
            crate::hooks::write_declared_trust_in_place(&file, &trust, container_workspace_path)?;
            Ok(std::fs::write(&marker, applied)?)
        });
        // A running container may still mount the old record, so a launch that
        // could not update it must not go on to reuse that container.
        return result.map_err(|e| {
            let action = if applies { "update" } else { "revoke" };
            e.context(format!(
                "cannot {action} the staged sandbox trust file for {tool}; refusing to reuse the container; make the file writable or remove the session's container and relaunch"
            ))
        });
    }

    // A declaration dropped since an earlier launch leaves its record staged, and a
    // running container may still mount it.
    if let Ok(stage) = crate::hooks::declared_sandbox_dir(instance_id) {
        blank_staged_tree(&stage.join("home"), None).map_err(|e| {
            e.context(format!(
                "cannot revoke the staged sandbox trust left by a removed declaration for {tool}; refusing to reuse the container; make the files writable or remove the session's container and relaunch"
            ))
        })?;
    }
    // A declaration that took over a bundled fallback owns its trust, even with none,
    // so the native mount's name-based record is not written for it.
    if declared.is_some() && crate::plugin::bundled_agents::contains(tool) {
        return Ok(());
    }

    let active_agent = resolve_active_agent(tool, command, session_config);
    let config_tool = active_agent.map_or(tool, |agent| agent.name);
    // A session whose agent reads its own config dir (a wrapper exporting
    // CLAUDE_CONFIG_DIR, say) is seeded there instead: the staged directory
    // below is mounted at the built-in default, which that agent never opens.
    let agent_config_dir = session_config.agent_config_dir_for(tool, &home);

    for mount in agent_config_mounts()
        .iter()
        .filter(|m| m.tool_name == config_tool)
    {
        let sandbox_dir = match agent_config_dir.as_ref() {
            Some(dir) => Ok(dir.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id)),
            None => sandbox_dir_for(mount, &home, Some(instance_id)),
        };
        let sandbox_dir = match sandbox_dir {
            Ok(dir) => dir,
            Err(e) => {
                tracing::warn!(target: "session.profile",
                    "Failed to resolve sandbox folder trust config for {}: {}", mount.tool_name, e
                );
                continue;
            }
        };
        if let Err(e) = std::fs::create_dir_all(&sandbox_dir)
            .with_context(|| format!("creating sandbox config dir {}", sandbox_dir.display()))
            .and_then(|_| {
                apply_folder_trust_config(
                    mount,
                    &sandbox_dir,
                    container_workspace_path,
                    is_yolo_mode,
                    agent_config_dir.is_none(),
                )
            })
        {
            tracing::warn!(target: "session.profile",
                "Failed to apply sandbox folder trust config for {} at {}: {}",
                mount.tool_name,
                sandbox_dir.display(),
                e
            );
        }
    }
    Ok(())
}

pub(crate) fn resolve_active_agent(
    tool: &str,
    command: Option<&str>,
    session_config: &super::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    resolve_executed_agent(tool, command, session_config).or_else(|| {
        // Legacy status-only provisioning never grants native conversation authority.
        if session_config.agent_execution_as.contains_key(tool) {
            return None;
        }
        match session_config.agent_detect_as.get(tool) {
            // A declaration takes the listing but not the detection it replaces,
            // so this keeps mounts and stores and grants no conversation authority.
            Some(name) => {
                crate::agents::get_agent(name).or_else(|| crate::agents::native_definition(name))
            }
            None => crate::agents::native_definition(tool),
        }
    })
}

fn resolve_executed_agent(
    tool: &str,
    command: Option<&str>,
    session_config: &super::SessionConfig,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    let command = command
        .or_else(|| session_config.custom_agents.get(tool).map(String::as_str))
        .or_else(|| crate::agents::get_agent(tool).map(|agent| agent.binary))
        .unwrap_or(tool);
    crate::session::Instance::execution_agent_for(tool, command, session_config).ok()
}

/// The identity a sandbox container's agent config mounts are built for. Mounts
/// follow the resolved agent and store roots follow the tool, so an alias
/// carries both. Fails rather than defaulting: defaults drop config-only
/// aliases, which would misread a valid container as built for another agent.
pub(crate) fn container_agent_identity(
    tool: &str,
    command: Option<&str>,
    profile: &str,
) -> Result<String> {
    let resolved_profile = super::effective_profile(profile);
    let session_config = super::profile_config::resolve_config(&resolved_profile)?.session;
    // A mount identity, never conversation authority: resolve the agent from
    // the same inputs as the label writer in `build_container_config`, so a
    // reused container is not rebuilt on every launch.
    Ok(agent_identity(
        tool,
        resolve_active_agent(tool, command, &session_config).map_or(tool, |a| a.name),
    ))
}

fn agent_identity(tool: &str, config_tool: &str) -> String {
    if tool == config_tool {
        tool.to_string()
    } else {
        format!("{tool}:{config_tool}")
    }
}

/// The managed Codex home for an instance, when its resolved agent uses Codex
/// configuration. This is also passed to `docker exec`, so pre-isolation
/// containers use their private child directory without being recreated.
pub(crate) fn managed_codex_home(
    tool: &str,
    command: Option<&str>,
    profile: &str,
    instance_id: &str,
) -> Result<Option<String>> {
    let resolved_profile = super::effective_profile(profile);
    let session_config = super::profile_config::resolve_config_or_warn(&resolved_profile).session;
    managed_codex_home_from_config(tool, command, &session_config, instance_id)
}

pub(crate) fn managed_codex_home_from_config(
    tool: &str,
    command: Option<&str>,
    session_config: &super::SessionConfig,
    instance_id: &str,
) -> Result<Option<String>> {
    crate::session::validate_instance_id(instance_id).map_err(|e| {
        anyhow::anyhow!("refusing to build Codex home for unsafe AOE_INSTANCE_ID: {e}")
    })?;
    let config_tool = resolve_active_agent(tool, command, session_config).map_or(tool, |a| a.name);
    Ok((config_tool == "codex").then(|| format!("/root/.codex/{instance_id}")))
}

fn agent_config_container_path(
    mount: &AgentConfigMount,
    container_home: &str,
    environment: &[EnvEntry],
) -> String {
    let default_path = format!("{}/{}", container_home, mount.container_suffix);
    if mount.tool_name != "codex" || mount.host_rel != ".codex" {
        return default_path;
    }

    let Some(codex_home) = environment
        .iter()
        .find(|entry| entry.key() == "CODEX_HOME")
        .map(EnvEntry::value)
    else {
        return default_path;
    };

    if codex_home == "/" || !codex_home.starts_with('/') {
        tracing::warn!(
            "Ignoring sandbox CODEX_HOME for Codex config mount because it is not a usable absolute container directory: {}",
            codex_home
        );
        return default_path;
    }

    let normalized = codex_home.trim_end_matches('/');
    if normalized.is_empty() {
        tracing::warn!(
            "Ignoring sandbox CODEX_HOME for Codex config mount because it resolves to an empty container directory"
        );
        return default_path;
    }

    normalized.to_string()
}

#[derive(Clone, Copy)]
pub(crate) struct ContainerAgentSelection<'a> {
    pub(crate) tool: &'a str,
    pub(crate) command: Option<&'a str>,
    /// The agent name a user selected via the agent's selected-agent flag (e.g.
    /// Kiro's `--agent NAME`), if any. When set, sidecar agent hooks are
    /// installed into that agent's sandbox config file rather than the
    /// standalone hooks agent, mirroring the host path so a sandboxed session
    /// running a user's own agent still reports status (Kiro has no global
    /// hooks). `None` for the default / no selection.
    selected_agent: Option<&'a str>,
    /// How the launch treats the credential file the agent's sandboxes share.
    credential_fold: CredentialFold,
    /// The launch's auth route; `None` counts as one that reads the shared credential.
    launch_auth: Option<&'a LaunchAuth>,
    declaration: Option<&'a LaunchDeclaration>,
}

impl<'a> ContainerAgentSelection<'a> {
    pub(crate) fn new(tool: &'a str, command: Option<&'a str>) -> Self {
        Self {
            tool,
            command,
            selected_agent: None,
            credential_fold: CredentialFold::Freshest,
            launch_auth: None,
            declaration: None,
        }
    }

    /// The tool, command and declaration a launch planned, read no further.
    pub(crate) fn for_launch(declaration: &'a LaunchDeclaration) -> Self {
        Self {
            declaration: Some(declaration),
            ..Self::new(&declaration.tool, declaration.command.as_deref())
        }
    }

    /// Use `declaration` instead of reading the registry again, when it was
    /// resolved for this tool and command, as a receipt replay's is.
    pub(crate) fn with_declaration(mut self, declaration: Option<&'a LaunchDeclaration>) -> Self {
        self.declaration = declaration.filter(|declaration| {
            declaration.tool == self.tool && declaration.command.as_deref() == self.command
        });
        self
    }

    pub(crate) fn pinned_declaration(&self) -> Option<&'a LaunchDeclaration> {
        self.declaration
    }

    /// The pinned declaration, else one resolved now.
    pub(crate) fn declaration(
        &self,
        session: &super::SessionConfig,
    ) -> std::borrow::Cow<'a, LaunchDeclaration> {
        self.declaration.map_or_else(
            || {
                std::borrow::Cow::Owned(LaunchDeclaration::resolve(
                    self.tool,
                    self.command,
                    session,
                ))
            },
            std::borrow::Cow::Borrowed,
        )
    }

    /// Set the auth route the launch runs with (see [`Self::launch_auth`]).
    pub(crate) fn with_launch_auth(mut self, auth: &'a LaunchAuth) -> Self {
        self.launch_auth = Some(auth);
        self
    }

    /// Set how the launch treats the shared credential file (see
    /// [`CredentialFold`]).
    pub(crate) fn with_credential_fold(mut self, fold: CredentialFold) -> Self {
        self.credential_fold = fold;
        self
    }

    /// Set the user-selected agent name (see [`Self::selected_agent`]).
    pub(crate) fn with_selected_agent(mut self, selected_agent: Option<&'a str>) -> Self {
        self.selected_agent = selected_agent;
        self
    }
}

/// A `volume_ignores` entry containing glob metacharacters is expanded against the
/// mounted workspace roots at container-create time (#2045); a literal entry is
/// concatenated onto each mount base unconditionally. This distinguishes the two.
pub(crate) fn has_glob_metachars(entry: &str) -> bool {
    entry.contains(['*', '?', '[', ']'])
}

/// Expand one glob `volume_ignores` entry against the host filesystem under each
/// mounted workspace root, returning the container-side mount paths for every
/// directory that matches right now.
///
/// `roots` is `(host_path, container_path)` for each project mount. Expansion is a
/// point-in-time snapshot: Docker needs concrete mount paths when the container
/// starts, so a directory created later by an in-container build is not shadowed.
/// Only directories are returned; files can't be ignore mounts. The glob's leading
/// host prefix is escaped so a literal `[` in the real path isn't treated as a
/// character class.
fn expand_glob_ignore(entry: &str, roots: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (host_base, container_base) in roots {
        let host_trimmed = host_base.trim_end_matches('/');
        let pattern = format!("{}/{}", glob::Pattern::escape(host_trimmed), entry);
        let matches = match glob::glob(&pattern) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    target: "session.profile",
                    "Skipping volume_ignores glob '{}': invalid pattern: {}",
                    entry, e
                );
                continue;
            }
        };
        for matched in matches {
            let path = match matched {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(target: "session.profile", "glob walk error for '{}': {}", entry, e);
                    continue;
                }
            };
            if !path.is_dir() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(host_trimmed) else {
                continue;
            };
            let rel = rel.to_string_lossy();
            // A glob can match `..` (`.?`) or a name containing `:`.
            if crate::session::validate_volume_ignore_format(&rel).is_err() {
                continue;
            }
            out.push(format!("{}/{}", container_base, rel));
        }
    }
    out
}

/// One glob `volume_ignores` entry paired with the directories it currently
/// matches, expressed as container-side mount paths. The empty-`matches` case is
/// kept (rather than dropped) so callers can tell "configured but matched nothing"
/// from "no glob configured".
#[derive(Debug, Clone)]
pub struct GlobIgnoreExpansion {
    pub pattern: String,
    pub matched_container_paths: Vec<String>,
}

/// Compute how glob `volume_ignores` entries would expand for a session rooted at
/// `project_path_str`, without creating any container. The TUI confirm gate and the
/// web preview endpoint both call this so they describe the exact snapshot
/// `build_container_config` will materialize. Literal (non-glob) entries are
/// excluded; an `Ok(vec![])` means nothing needs confirming.
pub fn preview_glob_volume_ignores(
    project_path_str: &str,
    workspace_info: Option<&crate::session::WorkspaceInfo>,
    volume_ignores: &[String],
) -> Result<Vec<GlobIgnoreExpansion>> {
    // An empty project path (scratch session) has no workspace to expand
    // against; globbing it would resolve to filesystem-root patterns. Nothing
    // to preview.
    if project_path_str.is_empty() {
        return Ok(Vec::new());
    }

    let glob_entries: Vec<&String> = volume_ignores
        .iter()
        .filter(|e| {
            crate::session::validate_volume_ignore_format(e).is_ok() && has_glob_metachars(e)
        })
        .collect();
    if glob_entries.is_empty() {
        return Ok(Vec::new());
    }

    let project_path = Path::new(project_path_str);
    let (project_volumes, _workspace_path) = if let Some(ws_info) = workspace_info {
        compute_workspace_volume_paths(project_path, ws_info)?
    } else {
        compute_volume_paths(project_path, project_path_str)?
    };
    let roots = glob_roots(&project_volumes);

    Ok(glob_entries
        .into_iter()
        .map(|pattern| GlobIgnoreExpansion {
            pattern: pattern.clone(),
            matched_container_paths: expand_glob_ignore(pattern, &roots),
        })
        .collect())
}

/// Read-only overlays for the git metadata host git follows and executes
/// from: `config`, `hooks`, `config.worktree` (read once
/// `extensions.worktreeConfig` is set) and, for a linked worktree, its `.git`
/// file plus the admin dir's `commondir` and `gitdir` pointers. A sandbox that
/// could write any of them would execute code outside the container, or
/// redirect host git to metadata it controls.
///
/// Candidates are every mounted path plus `repo_paths` (the project path and
/// the repos and worktrees a mount covers without a root of their own). Each path is mapped
/// through the mount containing it. Missing `hooks` and `config.worktree` are
/// created, otherwise the sandbox could create them; failing to is an error.
fn git_exec_surface_overlays(
    project_volumes: &[VolumeMount],
    repo_paths: &[PathBuf],
    create: bool,
) -> Result<Vec<VolumeMount>> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut overlays: Vec<VolumeMount> = Vec::new();
    let candidates = project_volumes
        .iter()
        .map(|v| PathBuf::from(&v.host_path))
        .chain(repo_paths.iter().cloned());
    for candidate in candidates {
        let Ok(repo) = git2::Repository::open(&candidate) else {
            continue;
        };
        let common = canon(repo.commondir());
        let admin = canon(repo.path());
        let mut protect = vec![
            (common.join("config"), false),
            (common.join("hooks"), true),
            (common.join("config.worktree"), false),
        ];
        if admin != common {
            protect.push((admin.join("config.worktree"), false));
            protect.push((admin.join("commondir"), false));
            protect.push((admin.join("gitdir"), false));
        }
        // A `.git` file can redirect host git to a gitdir the sandbox controls,
        // also when that gitdir is the common dir (bare-backed root, submodule).
        let dot_git = canon(repo.workdir().unwrap_or(&candidate)).join(".git");
        if dot_git.is_file() {
            protect.push((dot_git, false));
        }
        for (path, is_dir) in protect {
            // Decide coverage first: a git dir no mount covers gets no overlay,
            // so it must not be touched either.
            let Some((volume, root)) = project_volumes
                .iter()
                .map(|v| (v, canon(Path::new(&v.host_path))))
                .filter(|(_, root)| path.starts_with(root))
                .max_by_key(|(_, root)| root.as_os_str().len())
            else {
                continue;
            };
            let needed = is_dir || path.file_name().is_some_and(|n| n == "config.worktree");
            if needed && !create {
                // Fail where creating it would. A dangling link fails only as a directory.
                if path.symlink_metadata().is_err() {
                    let parent = path.parent().context("git path has no parent")?;
                    nix::unistd::access(parent, nix::unistd::AccessFlags::W_OK)
                        .with_context(|| format!("creating {}", path.display()))?;
                } else if is_dir && !path.is_dir() {
                    anyhow::bail!("{} is not a directory", path.display());
                }
            } else if is_dir {
                std::fs::create_dir_all(&path)
                    .with_context(|| format!("creating {}", path.display()))?;
            } else if needed {
                // Create-new: an existing file, or one a host git just wrote, is kept.
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(e).with_context(|| format!("creating {}", path.display()))
                    }
                }
            } else if !path.exists() {
                continue;
            }
            let container_path = Path::new(&volume.container_path)
                .join(path.strip_prefix(&root).unwrap_or(Path::new("")))
                .to_string_lossy()
                .to_string();
            if !overlays.iter().any(|o| o.container_path == container_path) {
                overlays.push(VolumeMount {
                    host_path: path.to_string_lossy().to_string(),
                    container_path,
                    read_only: true,
                });
            }
        }
    }
    Ok(overlays)
}

/// `(host_path, container_path)` pairs for the project mounts, the roots glob
/// `volume_ignores` are expanded against.
fn glob_roots(project_volumes: &[VolumeMount]) -> Vec<(String, String)> {
    project_volumes
        .iter()
        .map(|v| (v.host_path.clone(), v.container_path.clone()))
        .collect()
}

/// Produce a deterministic Docker volume name for a named volume_ignores mount.
///
/// Uses the full session ID as a prefix so volumes can be enumerated on deletion.
/// A short hash of the container path is appended to handle slug collisions.
fn named_volume_for(session_id: &str, container_path: &str) -> String {
    use std::hash::{Hash, Hasher};
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    let slug: String = sanitize(container_path.trim_start_matches('/'))
        .chars()
        .take(40)
        .collect();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    container_path.hash(&mut h);
    let hash = format!("{:x}", h.finish());
    let hash12 = &hash[..12.min(hash.len())];
    format!("aoe-vi-{}-{}-{}", session_id, slug, hash12)
}

/// The volume names a move stranded: the names the paths under `config.working_dir`
/// carried when the container was created at `previous_workdir` (#3742).
///
/// Scoped to the mounts that provably moved. A mount whose container path survives the
/// move keeps its volume even when this run's config fails to resolve it, which is what
/// a glob whose directory is absent from the host looks like.
///
/// Empty unless the mounts are established to have moved. `previous_workdir` is that
/// evidence, pinned on `SandboxInfo::container_workdir` at create for #2414: absent (a
/// session that never had a container, or an attach, which clears the pin) or equal to
/// this config's, and nothing moved. A resolve that fell through to the collapsed
/// `/workspace/{basename}` withholds it too, since there the workdir is provisional and
/// the apparent move may be nothing but that fallthrough.
pub(crate) fn stranded_named_ignore_volumes(
    config: &ContainerConfig,
    instance_id: &str,
    previous_workdir: Option<&str>,
) -> Vec<String> {
    let Some(previous) = previous_workdir else {
        return Vec::new();
    };
    if !config.named_ignore_volumes_authoritative || previous == config.working_dir {
        return Vec::new();
    }
    // A remapped name that the create is about to mount is a live cache, not a strand:
    // the previous workdir can be the mount root of a mount that survived.
    let live: std::collections::HashSet<&str> = config
        .named_ignore_volumes
        .iter()
        .map(|volume| volume.volume_name.as_str())
        .collect();
    let moved = format!("{}/", config.working_dir);
    config
        .named_ignore_volumes
        .iter()
        .filter_map(|volume| volume.container_path.strip_prefix(moved.as_str()))
        .map(|relative| named_volume_for(instance_id, &format!("{}/{}", previous, relative)))
        .filter(|name| !live.contains(name.as_str()))
        .collect()
}

/// Reject managed agent paths that would bypass the sandbox's private mounts.
/// Binds the session's host hook directory into the container, so sandbox hooks
/// can report. `None` when the directory is unavailable and pane detection takes over.
fn mount_hook_status_dir(
    instance_id: &str,
    volumes: &mut Vec<VolumeMount>,
) -> Result<Option<(PathBuf, String)>> {
    crate::session::validate_instance_id(instance_id).map_err(|e| {
        anyhow::anyhow!("refusing to mount hook directory: AOE_INSTANCE_ID failed validation: {e}")
    })?;
    match crate::hooks::ensure_instance_dir_path(instance_id) {
        Ok(hook_dir) => {
            let container_hook_path = format!(
                "{}/{instance_id}",
                crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER
            );
            volumes.push(VolumeMount {
                host_path: hook_dir.to_string_lossy().to_string(),
                container_path: container_hook_path.clone(),
                read_only: false,
            });
            Ok(Some((hook_dir, container_hook_path)))
        }
        Err(e) => {
            tracing::warn!(target: "session.profile",
                "Hook directory unavailable, skipping bind-mount; \
                 agent boots without agent hooks (pane detection takes over): {e:#}");
            Ok(None)
        }
    }
}

/// The active plugin declaration that runs `tool` in a sandbox when no built-in or
/// bundled agent covers it.
fn declared_sandbox_agent(
    tool: &str,
    command: Option<&str>,
    session_config: &super::SessionConfig,
) -> Option<crate::plugin::agent_integration::DeclaredAgent> {
    if crate::agents::get_agent(tool).is_some()
        || session_config
            .agent_command_override
            .get(tool)
            .is_some_and(|command| !command.trim().is_empty())
    {
        return None;
    }
    crate::plugin::agent_integration::declared_agent(
        crate::plugin::registry(),
        tool,
        session_config
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str()),
    )
    .filter(|agent| {
        command.is_none_or(|command| agent.contribution().command.as_deref() == Some(command))
    })
}

/// The config directory a declared sandbox mounts: the directory its declared
/// environment variable names in the container, else `rel` under the container
/// home. `None` when the declared directory is unsafe.
fn declared_container_dir(
    entry: &aoe_plugin_api::agent_integration::AgentIntegrationContribution,
    env_var: Option<&str>,
    rel: &Path,
) -> Option<String> {
    match env_var {
        Some(var) => entry
            .launch
            .as_ref()?
            .container_env
            .get(var)
            .filter(|dir| aoe_plugin_api::agent_integration::container_dir_ok(dir))
            .cloned(),
        None => {
            let dir = Path::new(CONTAINER_HOME).join(rel).display().to_string();
            let dir = dir.trim_end_matches('/').to_string();
            // An empty `rel` is the home directory itself, which only a file mount uses.
            (rel.as_os_str().is_empty()
                || aoe_plugin_api::agent_integration::container_dir_ok(&dir))
            .then_some(dir)
        }
    }
}

/// Whether binding at `target` would shadow, or be shadowed by, a bound mount.
fn overlaps_bound_mount(target: &str, bound: &[VolumeMount]) -> bool {
    bound.iter().any(|volume| {
        let (target, other) = (Path::new(target), Path::new(&volume.container_path));
        target.starts_with(other) || other.starts_with(target)
    })
}

/// What a plugin-declared sandbox mounts, staged per session outside the host
/// config because the agent has no [`agent_config_mounts`] entry: its hooks file in
/// one directory and its trust file in another.
struct DeclaredSandboxMounts {
    volumes: Vec<VolumeMount>,
    identity_publisher: Option<(PathBuf, String)>,
    identity_output: Option<(PathBuf, String)>,
}

fn stage_declared_sandbox(
    declared: &crate::plugin::agent_integration::DeclaredAgent,
    instance_id: &str,
    profile_config: &super::Config,
    bound: &[VolumeMount],
    yolo: bool,
) -> Result<DeclaredSandboxMounts> {
    let entry = declared.contribution();
    let stage = crate::hooks::declared_sandbox_dir(instance_id)?;
    let mut mounts = DeclaredSandboxMounts {
        volumes: Vec::new(),
        identity_publisher: None,
        identity_output: None,
    };
    // A failure here must not cost the trust mount below.
    if let Some(hooks) = &entry.hooks {
        let staged = (|| -> Result<()> {
            let agent_hooks_enabled = profile_config.session.agent_hooks;
            let events = declared
                .with_definition(|agent| {
                    crate::agents::resolved_hook_events(agent, profile_config).map(|mut events| {
                        if !agent_hooks_enabled {
                            events.retain(|event| event.identity_field.is_some());
                            for event in &mut events {
                                event.status = None;
                            }
                        }
                        events
                    })
                })
                .transpose()?
                .unwrap_or_default();
            let settings = Path::new(&hooks.settings_rel_path);
            let (Some(rel_dir), Some(leaf)) = (settings.parent(), settings.file_name()) else {
                anyhow::bail!(
                    "declared settings path {} has no directory",
                    settings.display()
                );
            };
            let config_dir = stage.join("config");
            std::fs::create_dir_all(&config_dir)?;
            let settings_file = config_dir.join(leaf);
            let target = crate::hooks::HookInstallTarget::Sandbox;
            match hooks.format {
                aoe_plugin_api::agent_integration::AgentHookFormat::JsonSettings => {
                    crate::hooks::install_declared_hooks(&settings_file, &events, target)
                }
                aoe_plugin_api::agent_integration::AgentHookFormat::JsonNamedGroups => {
                    crate::hooks::install_named_group_hooks(&settings_file, &events, target)
                }
            }?;
            if settings_file.is_file() {
                let container_dir =
                    declared_container_dir(entry, hooks.config_dir_env_var.as_deref(), rel_dir)
                        .filter(|dir| !overlaps_bound_mount(dir, bound))
                        .with_context(|| {
                            "the declared container directory is unsafe or overlaps a mount"
                        })?;
                if !events.is_empty() {
                    mounts.identity_output =
                        mount_hook_status_dir(instance_id, &mut mounts.volumes)?;
                    if events.iter().any(|event| event.identity_field.is_some()) {
                        mounts.identity_publisher = Some((
                            settings_file.clone(),
                            format!("{container_dir}/{}", leaf.to_string_lossy()),
                        ));
                    }
                }
                mounts.volumes.push(VolumeMount {
                    host_path: config_dir.to_string_lossy().to_string(),
                    container_path: container_dir,
                    read_only: false,
                });
            }
            Ok(())
        })();
        if let Err(e) = staged {
            tracing::warn!(target: "session.profile",
                "Failed to stage sandbox hooks for {}: {e:#}", entry.tool);
        }
    }
    if let Some(trust) = &entry.trust {
        let file = stage.join("home").join(&trust.file);
        if file.is_file() && crate::hooks::declared_trust_applies_in_sandbox(trust, yolo) {
            // Validation refuses these overlaps too: one path cannot be both a file
            // and a directory, and a mount over the staged hooks file would hide it.
            let target =
                declared_container_dir(entry, trust.config_dir_env_var.as_deref(), Path::new(""))
                    .map(|dir| format!("{dir}/{}", trust.file))
                    .filter(|target| {
                        !overlaps_bound_mount(target, bound) && !entry.hooks_and_trust_overlap()
                    });
            match target {
                Some(container_path) => mounts.volumes.push(VolumeMount {
                    host_path: file.to_string_lossy().to_string(),
                    container_path,
                    read_only: false,
                }),
                None => tracing::warn!(target: "session.profile",
                    "Not mounting the declared trust file for {}: its container directory is unsafe or overlaps a mount",
                    entry.tool),
            }
        }
    }
    Ok(mounts)
}

/// Drops the staged declared trust files before a container is created, so one that
/// [`blank_staged_file`] cannot clear, or one an earlier file name left where the new
/// path needs a directory or a file, never blocks it. The caller guarantees no earlier
/// container is left to mount them.
pub(crate) fn discard_staged_declared_trust(
    selection: ContainerAgentSelection<'_>,
    session_config: &super::SessionConfig,
    instance_id: &str,
) {
    let tool = selection.tool;
    if selection
        .declaration(session_config)
        .agent
        .as_ref()
        .and_then(|declared| declared.contribution().trust.as_ref())
        .is_none()
    {
        return;
    }
    let result = crate::hooks::declared_sandbox_dir(instance_id).and_then(|stage| {
        match std::fs::remove_dir_all(stage.join("home")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    });
    if let Err(e) = result {
        tracing::warn!(target: "session.profile",
            "Failed to discard the staged sandbox trust file for {tool}: {e:#}");
    }
}

/// Blanks a staged file to `{}` through the same inode. A link, FIFO or hardlinked file
/// is refused, not replaced: a reused container may still mount the old inode.
fn blank_staged_file(file: &Path) -> Result<()> {
    match std::fs::symlink_metadata(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => {
            use std::io::Write;
            let mut open = crate::hooks::open_regular_for_write(file)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "staged trust file {} is not a lone regular file; remove the session's container and relaunch",
                    file.display()
                )
            })?;
            open.set_len(0)?;
            open.write_all(b"{}")
                .with_context(|| format!("blanking {}", file.display()))
        }
    }
}

/// Blanks every file under `dir` except `keep`, never following a symlink.
fn blank_staged_tree(dir: &Path, keep: Option<&Path>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.with_context(|| format!("reading {}", dir.display()))?,
    };
    for entry in entries {
        let path = entry?.path();
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            blank_staged_tree(&path, keep)?;
        } else if !kind.is_symlink() && keep != Some(path.as_path()) {
            blank_staged_file(&path)?;
        }
    }
    Ok(())
}

fn require_environment_path(environment: &[EnvEntry], key: &str, expected: &str) -> Result<()> {
    if let Some(actual) = environment
        .iter()
        .find(|entry| entry.key() == key)
        .map(EnvEntry::value)
    {
        if Path::new(actual) != Path::new(expected) {
            anyhow::bail!(
                "sandbox environment sets {key}={actual}, but AoE mounts the managed agent config at {expected}; remove this sandbox environment or per-session override, or set it to {expected}"
            );
        }
    }
    Ok(())
}

pub(crate) fn validate_container_home(
    environment: &[EnvEntry],
    container_home: &str,
) -> Result<()> {
    require_environment_path(environment, "HOME", container_home)
}

fn validate_managed_container_environment(
    environment: &[EnvEntry],
    active_agent: Option<&crate::agents::AgentDef<'_>>,
    container_home: &str,
    mounts: &[AgentConfigMount],
) -> Result<()> {
    validate_container_home(environment, container_home)?;
    if let Some(agent) = active_agent {
        for &(key, expected) in agent.container_env.iter().filter(|(key, _)| {
            mounts
                .iter()
                .chain(agent_config_mounts())
                .any(|mount| mount.config_dir_env_var.as_deref() == Some(*key))
        }) {
            require_environment_path(environment, key, expected)?;
        }
    }
    Ok(())
}

/// Whether the session requests the agent's approval bypass.
#[derive(Default, Clone, Copy)]
pub(crate) struct SandboxYolo {
    pub(crate) enabled: bool,
}

/// `host:container[:ro]`, or `None` when malformed.
fn parse_extra_volume(entry: &str) -> Option<VolumeMount> {
    let parts: Vec<&str> = entry.splitn(3, ':').collect();
    (parts.len() >= 2).then(|| VolumeMount {
        host_path: parts[0].to_string(),
        container_path: parts[1].to_string(),
        read_only: parts.get(2) == Some(&"ro"),
    })
}

/// The project mounts and the `extra_volumes` that override them, with the working
/// directory a create would use. Reads configuration only: no credentials, agent
/// content or launch state is prepared.
pub(crate) fn planned_workspace_mounts(
    project_path_str: &str,
    workspace_info: Option<&crate::session::WorkspaceInfo>,
    extra_volumes: &[String],
) -> Result<(Vec<VolumeMount>, String)> {
    let project_path = Path::new(project_path_str);
    let (mut volumes, working_dir) = if let Some(ws_info) = workspace_info {
        compute_workspace_volume_paths(project_path, ws_info)?
    } else {
        let (volumes, path, _) = compute_volume_paths_with_resolve(project_path, project_path_str)?;
        (volumes, path)
    };
    volumes.extend(
        extra_volumes
            .iter()
            .filter_map(|entry| parse_extra_volume(entry)),
    );
    // Last writer wins, as in the launch's own deduplication.
    let mut seen = std::collections::HashSet::new();
    let mut planned: Vec<VolumeMount> = volumes
        .into_iter()
        .rev()
        .filter(|volume| seen.insert(volume.container_path.clone()))
        .collect();
    planned.reverse();
    Ok((planned, working_dir))
}

/// Whether the managed file wins at the credential destination, using the
/// same last-writer-wins order as the final volume list.
fn selects_shared_credential(
    extra_volumes: &[VolumeMount],
    container_dir: &str,
    store: &Path,
    name: &str,
) -> bool {
    let target = format!("{container_dir}/{name}");
    let Some(bind) = extra_volumes
        .iter()
        .rfind(|bind| bind.container_path == target)
    else {
        return true;
    };
    let Some(shared) = shared_credential_path(store, name) else {
        return false;
    };
    same_credential_source(Path::new(&bind.host_path), &shared)
}

/// Naming the managed file through an alias still uses that file.
pub(crate) fn same_credential_source(source: &Path, shared: &Path) -> bool {
    source == shared
        || std::fs::metadata(source)
            .ok()
            .zip(std::fs::metadata(shared).ok())
            .is_some_and(|(source, shared)| {
                crate::session::storage::same_filesystem_identity(&source, &shared)
            })
}

fn home_seed_mountable(
    store: &crate::session::anchored_fs::AnchoredDir,
    filename: &str,
) -> Result<bool> {
    Ok(store
        .entry_stat(Path::new(filename))?
        .is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFREG && stat.st_nlink == 1))
}

/// What a config build may touch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigPass<'a> {
    /// Check only mounts independent of a pending hook's environment.
    CheckMounts,
    /// Refuse what the build would, writing nothing in a store or a repository:
    /// the store may still have to move, which removes the container it is mounted in. `legacy_store` holds the
    /// plan recorded for a move out of the store its agent's sandboxes shared.
    Check {
        legacy_store: Option<&'a [crate::session::SandboxStoreTransitionPath]>,
    },
    Build,
    /// Build what [`Self::Check`] passed, whose container and store are gone:
    /// decide neither the config directory nor the credential again.
    Admitted,
}

/// Build a sandboxed container config with the selected profile's overrides;
/// `None` when `pass` only checks. An empty profile uses the configured default.
#[expect(
    clippy::too_many_arguments,
    reason = "the check and the build take one set of inputs"
)]
pub(crate) fn build_container_config(
    project_path_str: &str,
    sandbox_info: &SandboxInfo,
    agent_selection: ContainerAgentSelection<'_>,
    yolo: SandboxYolo,
    instance_id: &str,
    workspace_info: Option<&crate::session::WorkspaceInfo>,
    launch_config: &crate::session::LaunchConfig,
    pass: ConfigPass<'_>,
) -> Result<Option<ContainerConfig>> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Could not find home directory"))?;
    crate::session::validate_instance_id(instance_id).map_err(|e| {
        anyhow::anyhow!("refusing to build sandbox config for unsafe AOE_INSTANCE_ID: {e}")
    })?;

    let project_path = Path::new(project_path_str);
    let profile_config = &launch_config.profile;
    let profile_session_config = &profile_config.session;
    // The mount plan and the store's first fill share one registry read.
    let declaration = agent_selection.declaration(profile_session_config);
    let agent_selection = agent_selection.with_declaration(Some(&*declaration));
    let plugin_agent = declaration.agent.as_ref();
    let active_agent = if plugin_agent.is_none() {
        resolve_active_agent(
            agent_selection.tool,
            agent_selection.command,
            profile_session_config,
        )
    } else {
        None
    };
    let config_tool = active_agent.map_or(agent_selection.tool, |agent| agent.name);

    // A workspace mounts its own dir plus every main repo, a bare-repo worktree
    // mounts the whole bare repo with working_dir inside it, and a sibling
    // worktree mounts the main repo and the worktree separately. A workspace
    // resolve is always Resolved: it derives mounts from each repo's stored
    // `main_repo_path` and never falls back to `find_main_repo`.
    let (project_volumes, workspace_path, mount_resolve) = if let Some(ws_info) = workspace_info {
        let (volumes, path) = compute_workspace_volume_paths(project_path, ws_info)?;
        (volumes, path, MountResolve::Resolved)
    } else {
        compute_volume_paths_with_resolve(project_path, project_path_str)?
    };

    // Collect all paths that should receive volume_ignores: the workspace_path
    // (where builds happen) plus every project mount root (which may differ in
    // bare-repo layouts where workspace_path is a subdirectory of the mount).
    let mut volume_ignore_bases: Vec<String> = project_volumes
        .iter()
        .map(|v| v.container_path.clone())
        .collect();
    if !volume_ignore_bases.contains(&workspace_path) {
        volume_ignore_bases.push(workspace_path.clone());
    }

    // (host, container) roots for expanding glob volume_ignores against the live
    // filesystem. Captured before `project_volumes` is moved into `volumes`.
    let glob_roots = glob_roots(&project_volumes);

    let mut volumes = project_volumes;
    let git_candidates: Vec<PathBuf> = match workspace_info {
        Some(ws) => ws
            .repos
            .iter()
            .flat_map(|r| [&r.main_repo_path, &r.worktree_path])
            .map(PathBuf::from)
            .collect(),
        None => vec![project_path.to_path_buf()],
    };
    // A runtime that mounts read-only volumes read-write would get no-op overlays.
    if crate::containers::get_container_runtime().supports_read_only_volumes() {
        let create = !matches!(pass, ConfigPass::Check { .. } | ConfigPass::CheckMounts);
        volumes.extend(git_exec_surface_overlays(
            &volumes,
            &git_candidates,
            create,
        )?);
    }

    let sandbox_config = launch_config.sandbox();

    // Resolve volume_ignores into concrete container mount paths. Literal entries
    // mount unconditionally at every workspace base (the path need not exist yet,
    // since the anonymous/named volume shadows it once created). Glob entries are
    // expanded against the host filesystem now (#2045): a point-in-time snapshot,
    // since Docker needs concrete mount paths when the container starts.
    let mut resolved_ignore_paths: Vec<String> = Vec::new();
    for ignore in &sandbox_config.volume_ignores {
        // Repo TOML is only type-checked; an entry like `../..:/host` would
        // otherwise become a host bind mount.
        if let Err(reason) = crate::session::validate_volume_ignore_format(ignore) {
            tracing::warn!(
                target: "session.profile",
                "Ignoring sandbox.volume_ignores entry {ignore:?}: {reason}"
            );
            continue;
        }
        if has_glob_metachars(ignore) {
            resolved_ignore_paths.extend(expand_glob_ignore(ignore, &glob_roots));
        } else {
            for base_path in &volume_ignore_bases {
                resolved_ignore_paths.push(format!("{}/{}", base_path, ignore));
            }
        }
    }

    // A ':' (from the project path) would make `-v` read the mask as a bind spec.
    if let Some(path) = resolved_ignore_paths.iter().find(|p| p.contains(':')) {
        anyhow::bail!(
            "Cannot mask {path}: a ':' in the path would be read as a bind-mount spec. \
             Rename the directory or remove the entry from sandbox.volume_ignores"
        );
    }

    // A hook can override configured HOME and agent config paths.
    if pass == ConfigPass::CheckMounts {
        return Ok(None);
    }

    let mut environment = collect_environment(sandbox_config, sandbox_info);
    // Pin HOME rather than inheriting the image's default.
    if !environment.iter().any(|entry| entry.key() == "HOME") {
        environment.push(EnvEntry::Literal {
            key: "HOME".to_string(),
            value: CONTAINER_HOME.to_string(),
        });
    }
    let mounts = launch_config_mounts(plugin_agent.as_ref().map(|agent| agent.contribution()));
    validate_managed_container_environment(&environment, active_agent, CONTAINER_HOME, &mounts)?;
    if let Some(agent) = &plugin_agent {
        agent
            .with_definition(|agent| {
                validate_managed_container_environment(
                    &environment,
                    Some(agent),
                    CONTAINER_HOME,
                    &mounts,
                )
            })
            .transpose()?;
    }
    if !environment.iter().any(|entry| entry.key() == "CODEX_HOME") {
        if let Some(codex_home) = managed_codex_home_from_config(
            agent_selection.tool,
            agent_selection.command,
            profile_session_config,
            instance_id,
        )? {
            environment.push(EnvEntry::Literal {
                key: "CODEX_HOME".to_string(),
                value: codex_home,
            });
        }
    }

    let declared_config_dir =
        profile_session_config.agent_config_dir_for(agent_selection.tool, &home);
    // Global-only and read without the repo merge.
    let credential_fold = agent_selection
        .credential_fold
        .under(profile_config.sandbox.shared_credential);
    // `sandbox()` has filtered out repo overrides of host binds.
    let extra_volumes: Vec<_> = sandbox_config
        .extra_volumes
        .iter()
        .filter_map(|entry| {
            let volume = parse_extra_volume(entry);
            if volume.is_none() && !matches!(pass, ConfigPass::Check { .. }) {
                tracing::warn!(target: "session.profile", "Ignoring malformed extra_volume entry: {}", entry);
            }
            volume
        })
        .collect();
    let active_mounts = || mounts.iter().filter(|m| m.tool_name == config_tool);
    let plan_mount = |mount: &AgentConfigMount, environment: &[EnvEntry]| {
        let host = declared_config_dir
            .clone()
            .unwrap_or_else(|| home.join(&mount.host_rel));
        let store = host.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
        let container_path = agent_config_container_path(mount, CONTAINER_HOME, environment);
        let needs_shared = pass != ConfigPass::Admitted
            && mount.credential.is_some_and(|credential| {
                agent_selection
                    .launch_auth
                    .is_none_or(|auth| credential.needs(auth))
                    && selects_shared_credential(
                        &extra_volumes,
                        &container_path,
                        &store,
                        credential.file(),
                    )
            });
        (host, store, container_path, needs_shared)
    };

    if let ConfigPass::Check { legacy_store } = pass {
        for mount in active_mounts() {
            let (host, _, _, needs_shared) = plan_mount(mount, &environment);
            check_moving_credential(
                mount,
                &host,
                instance_id,
                legacy_store,
                credential_fold,
                needs_shared,
            )?;
        }
        return Ok(None);
    }

    // Bind-mount the session's managed artifact dir and point the agent at it
    // via AOE_ARTIFACT_DIR, so screenshots/status files the agent writes land
    // in the host dir the dashboard can serve. See #2587.
    if let Ok(host_artifact_dir) = crate::session::artifacts::session_artifact_dir(instance_id) {
        volumes.push(VolumeMount {
            host_path: host_artifact_dir.to_string_lossy().to_string(),
            container_path: crate::session::artifacts::CONTAINER_ARTIFACT_DIR.to_string(),
            read_only: false,
        });
        environment.push(EnvEntry::Literal {
            key: crate::session::artifacts::ARTIFACT_DIR_ENV.to_string(),
            value: crate::session::artifacts::CONTAINER_ARTIFACT_DIR.to_string(),
        });
    }

    // Mounted whether or not a plugin serves MCP yet: mounts are fixed at container creation.
    #[cfg(target_os = "linux")]
    volumes.extend(crate::session::mcp::plugin_socket::sandbox_volume());

    let gitconfig = home.join(".gitconfig");
    if gitconfig.exists() {
        volumes.push(VolumeMount {
            host_path: gitconfig.to_string_lossy().to_string(),
            container_path: format!("{}/.gitconfig", CONTAINER_HOME),
            read_only: true,
        });
    }

    if sandbox_config.mount_ssh {
        let ssh_dir = home.join(".ssh");
        if ssh_dir.exists() {
            volumes.push(VolumeMount {
                host_path: ssh_dir.to_string_lossy().to_string(),
                container_path: format!("{}/.ssh", CONTAINER_HOME),
                read_only: true,
            });
        }
    }

    // Mount GCP credentials at the well-known ADC path for Claude+Vertex.
    // `CLAUDE_CODE_USE_VERTEX` is Claude-specific, so a globally exported flag
    // must not hand GCP creds to other agents. `GOOGLE_APPLICATION_CREDENTIALS`
    // is not forwarded: client libraries find the well-known path themselves.
    if agent_selection.tool == "claude"
        && crate::session::environment::vertex_enabled(sandbox_info.provider.as_deref())
    {
        let container_cred_path = format!(
            "{}/.config/gcloud/application_default_credentials.json",
            CONTAINER_HOME
        );
        if let Ok(cred_path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
            let cred_file = std::path::Path::new(&cred_path);
            if cred_file.exists() {
                volumes.push(VolumeMount {
                    host_path: cred_path.clone(),
                    container_path: container_cred_path,
                    read_only: true,
                });
            } else {
                tracing::warn!(target: "session.profile",
                    "GOOGLE_APPLICATION_CREDENTIALS points to non-existent file: {}",
                    cred_path
                );
            }
        } else {
            let adc_path = home.join(".config/gcloud/application_default_credentials.json");
            if adc_path.exists() {
                volumes.push(VolumeMount {
                    host_path: adc_path.to_string_lossy().to_string(),
                    container_path: container_cred_path,
                    read_only: true,
                });
            }
        }
    }

    // Bind only the resolved agent's config, including declared custom roots.
    let mut active_sandbox_config: Option<(&AgentConfigMount, PathBuf)> = None;
    let auto_propagate = launch_config.global.skills.auto_propagate;
    let mut shared_credential_mounts = Vec::new();
    let mut unmounted_credential_targets = Vec::new();
    let mut identity_publisher_installed = false;
    let mut identity_publisher_path: Option<(PathBuf, String)> = None;
    let mut identity_output_path: Option<(PathBuf, String)> = None;
    let mut plugin_sidecar_publisher = false;
    let content_roots = sandbox_content_roots(
        agent_selection.tool,
        agent_selection.command,
        profile_session_config,
        &home,
        instance_id,
    )?;
    let _content_admission = crate::migrations::v033_isolate_sandbox_content::ensure_fresh_content(
        &crate::session::get_app_dir()?,
        &home,
        instance_id,
        agent_selection,
        &content_roots,
        profile_config,
        Path::new(&workspace_path),
    )?;
    for mount in active_mounts() {
        let (host, store, container_path, needs_shared) = plan_mount(mount, &environment);
        let sandbox_dir = prepare_sandbox_dir_from(
            mount,
            host,
            store,
            &home,
            credential_fold,
            needs_shared,
            auto_propagate,
            profile_session_config,
            Path::new(&workspace_path),
        )
        .map_err(|error| {
            // Its message is the recovery, so no context may hide it.
            if error.is::<HiddenCredentialCopy>() {
                error
            } else {
                error.context(format!(
                    "preparing isolated {} configuration",
                    mount.host_rel
                ))
            }
        })?;
        active_sandbox_config = Some((mount, sandbox_dir.clone()));

        tracing::debug!(target: "session.profile",
            "Sandbox dir ready for {}, binding {} -> {}",
            mount.host_rel,
            sandbox_dir.display(),
            container_path
        );
        if let Some((name, shared)) = mount.credential.map(Credential::file).and_then(|name| {
            shared_credential_path(&sandbox_dir, name).map(|shared| (name, shared))
        }) {
            let container_path = format!("{container_path}/{name}");
            if shared.is_file() {
                shared_credential_mounts.push(container_path.clone());
                volumes.push(VolumeMount {
                    host_path: shared.to_string_lossy().to_string(),
                    container_path,
                    read_only: false,
                });
            } else if extra_volumes
                .iter()
                .any(|volume| volume.container_path == container_path)
            {
                // An authorized explicit bind still supplies this destination
                // when preparing the managed source failed.
                shared_credential_mounts.push(container_path);
            } else {
                unmounted_credential_targets.push(container_path);
            }
        }
        volumes.push(VolumeMount {
            host_path: sandbox_dir.to_string_lossy().to_string(),
            container_path,
            read_only: false,
        });

        if !mount.home_seed_files.is_empty() {
            let store = crate::session::anchored_fs::AnchoredDir::open(&sandbox_dir)?;
            for &(filename, _) in &mount.home_seed_files {
                if !home_seed_mountable(&store, filename)? {
                    continue;
                }
                let file_path = sandbox_dir.join(filename);
                volumes.push(VolumeMount {
                    host_path: file_path.to_string_lossy().to_string(),
                    container_path: format!("{}/{}", CONTAINER_HOME, filename),
                    read_only: false,
                });
            }
        }
    }

    // A plugin-owned tool reports status or session identity into the hook
    // directory, and its provider runs inside the container. Mount only this
    // session's directory so the host reads what the container writes, and name
    // it so a provider need not infer the path from its own uid. A launch-only
    // declaration can neither report status nor publish an id, so it gets no
    // host-backed writable directory.
    if plugin_agent
        .as_ref()
        .is_some_and(|agent| agent.writes_session_hook_dir())
    {
        crate::session::validate_instance_id(instance_id).map_err(|e| {
            anyhow::anyhow!(
                "refusing to mount hook directory: AOE_INSTANCE_ID failed validation: {e}"
            )
        })?;
        match crate::hooks::ensure_instance_dir_path(instance_id) {
            Ok(hook_dir) => {
                let container_hook_path = format!(
                    "{}/{instance_id}",
                    crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER
                );
                volumes.push(VolumeMount {
                    host_path: hook_dir.to_string_lossy().to_string(),
                    container_path: container_hook_path.clone(),
                    read_only: false,
                });
                environment.push(EnvEntry::Literal {
                    key: INTEGRATION_DIR_ENV.to_string(),
                    value: container_hook_path.clone(),
                });
                // The plugin's extension ships with the plugin, so core installs
                // no hook file to prove it publishes identity; the mounted
                // directory it writes into is the evidence.
                if plugin_agent
                    .as_ref()
                    .is_some_and(|agent| agent.publishes_sandbox_sidecar())
                {
                    plugin_sidecar_publisher = true;
                    identity_output_path = Some((hook_dir.clone(), container_hook_path));
                }
            }
            Err(e) => {
                tracing::warn!(target: "session.profile",
                    "Hook directory unavailable, skipping bind-mount; \
                     provider status stays with pane detection: {e:#}");
            }
        }
    }

    let agent_hooks_enabled = profile_session_config.agent_hooks;
    if let Some(agent) = active_agent {
        let identity_hooks_required = agent.hook_config.as_ref().is_some_and(|config| {
            config
                .events
                .iter()
                .any(|event| event.identity_field.is_some())
        }) || agent.sidecar_hooks.as_ref().is_some_and(|config| {
            config
                .events
                .iter()
                .any(|event| event.identity_field.is_some())
        });
        if agent.sidecar_hooks.is_some() || agent.hook_config.is_some() {
            // Sidecar agents (hermes YAML, kiro per-agent JSON) use schemas the
            // generic hook_config path below cannot emit; they install through
            // their SidecarHooks installer at the sandbox config subpath.
            if agent_hooks_enabled || identity_hooks_required {
                identity_output_path = mount_hook_status_dir(instance_id, &mut volumes)?;
            }

            if let Some(sidecar) = &agent.sidecar_hooks {
                let mut events = match crate::agents::resolved_sidecar_hook_events(
                    agent,
                    profile_config,
                ) {
                    Ok(events) => events,
                    Err(e) => {
                        tracing::warn!(target: "session.profile", "Failed to resolve {} hooks in sandbox: {}", agent.name, e);
                        Vec::new()
                    }
                };
                if !agent_hooks_enabled {
                    events.retain(|event| event.identity_field.is_some());
                    for event in &mut events {
                        event.status = None;
                    }
                }
                let config_file =
                    active_sandbox_config
                        .as_ref()
                        .and_then(|(mount, sandbox_dir)| {
                            let prefix = Path::new(&mount.host_rel).join(SANDBOX_SUBDIR);
                            let relative = Path::new(sidecar.sandbox_config_subpath)
                                .strip_prefix(prefix)
                                .ok()?;
                            sidecar
                                .selected_agent_hooks
                                .as_ref()
                                .zip(agent_selection.selected_agent)
                                .and_then(|(selected, name)| {
                                    let agents_dir = sandbox_dir.join(relative.parent()?);
                                    Some((selected.resolve_config_file)(&agents_dir, name))
                                })
                                .or_else(|| Some(sandbox_dir.join(relative)))
                        });
                if let Some(config_file) = config_file {
                    match (sidecar.install)(
                        &config_file,
                        crate::hooks::HookInstallTarget::Sandbox,
                        &events,
                    ) {
                        Ok(()) => {
                            let publishes_identity =
                                events.iter().any(|event| event.identity_field.is_some());
                            identity_publisher_installed |= publishes_identity;
                            if publishes_identity {
                                if let Some((mount, sandbox_dir)) = active_sandbox_config.as_ref() {
                                    if let Ok(relative) = config_file.strip_prefix(sandbox_dir) {
                                        identity_publisher_path = Some((
                                            config_file.clone(),
                                            Path::new(&agent_config_container_path(
                                                mount,
                                                CONTAINER_HOME,
                                                &environment,
                                            ))
                                            .join(relative)
                                            .to_string_lossy()
                                            .into_owned(),
                                        ));
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(target: "session.profile", "Failed to install {} hooks in sandbox: {}", agent.name, e)
                        }
                    }
                } else {
                    tracing::warn!(target: "session.profile", "No sandbox config mount for {} hooks", agent.name);
                }
            } else if let Some(hook_cfg) = &agent.hook_config {
                let mut events = match crate::agents::resolved_hook_events(agent, profile_config) {
                    Ok(events) => events,
                    Err(e) => {
                        tracing::warn!(target: "session.profile", "Failed to resolve hooks in sandbox config: {}", e);
                        Vec::new()
                    }
                };
                if !agent_hooks_enabled {
                    events.retain(|event| event.identity_field.is_some());
                    for event in &mut events {
                        event.status = None;
                    }
                }
                let settings_file =
                    active_sandbox_config
                        .as_ref()
                        .and_then(|(mount, sandbox_dir)| {
                            Path::new(hook_cfg.settings_rel_path)
                                .strip_prefix(&mount.host_rel)
                                .ok()
                                .map(|relative| sandbox_dir.join(relative))
                        });
                if let Some(settings_file) = settings_file {
                    // `false` means nothing landed (Codex's `hooks` feature is off), so no
                    // publisher may be reported for this launch.
                    let result = match hook_cfg.format {
                        crate::agents::HookFormat::CodexJson => {
                            crate::hooks::install_codex_json_hooks(
                                &settings_file,
                                &events,
                                crate::hooks::HookInstallTarget::Sandbox,
                            )
                        }
                        crate::agents::HookFormat::JsonSettings => crate::hooks::install_hooks(
                            &settings_file,
                            &events,
                            crate::hooks::HookInstallTarget::Sandbox,
                        )
                        .map(|()| true),
                        crate::agents::HookFormat::JsonNamedGroups => {
                            crate::hooks::install_named_group_hooks(
                                &settings_file,
                                &events,
                                crate::hooks::HookInstallTarget::Sandbox,
                            )
                            .map(|()| true)
                        }
                    };
                    match result {
                        Ok(installed) => {
                            let publishes_identity = installed
                                && events.iter().any(|event| event.identity_field.is_some());
                            identity_publisher_installed |= publishes_identity;
                            if publishes_identity {
                                if let Some((mount, sandbox_dir)) = active_sandbox_config.as_ref() {
                                    if let Ok(relative) = settings_file.strip_prefix(sandbox_dir) {
                                        identity_publisher_path = Some((
                                            settings_file.clone(),
                                            Path::new(&agent_config_container_path(
                                                mount,
                                                CONTAINER_HOME,
                                                &environment,
                                            ))
                                            .join(relative)
                                            .to_string_lossy()
                                            .into_owned(),
                                        ));
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(target: "session.profile", "Failed to install hooks in sandbox config: {}", e)
                        }
                    }
                } else {
                    tracing::warn!(target: "session.profile", "No sandbox config mount for {} hooks", agent.name);
                }
            }
        }
    }

    if let Some(agent) = active_agent {
        for &(key, value) in agent.container_env {
            environment.push(EnvEntry::Literal {
                key: key.to_string(),
                value: value.to_string(),
            });
        }
        if yolo.enabled {
            // Multi-generation approval is resolved only after the container starts.
            if let Some(crate::agents::YoloMode::EnvVar(key, value)) = agent.yolo.as_ref() {
                environment.push(EnvEntry::Literal {
                    key: key.to_string(),
                    value: value.to_string(),
                });
            }
        }
    }
    if let Some(agent) = &plugin_agent {
        agent.with_definition(|agent| {
            for &(key, value) in agent.container_env {
                environment.push(EnvEntry::Literal {
                    key: key.to_owned(),
                    value: value.to_owned(),
                });
            }
            if yolo.enabled {
                if let Some(crate::agents::YoloMode::EnvVar(key, value)) = agent.yolo.as_ref() {
                    environment.push(EnvEntry::Literal {
                        key: (*key).to_owned(),
                        value: (*value).to_owned(),
                    });
                }
            }
        });
    }

    // The agent registry distinguishes approval gates from startup-only trust prompts.
    // A new container mounts only what applies, so a failed revocation is not fatal here.
    if let Err(e) = ensure_folder_trust_config_for_active_agent(
        agent_selection,
        profile_session_config,
        instance_id,
        &workspace_path,
        yolo.enabled,
    ) {
        tracing::warn!(target: "session.profile", "{e:#}");
    }
    if let Some(declared) = &plugin_agent {
        match stage_declared_sandbox(
            declared,
            instance_id,
            profile_config,
            &volumes,
            yolo.enabled,
        ) {
            Ok(staged) => {
                volumes.extend(staged.volumes);
                identity_output_path = identity_output_path.or(staged.identity_output);
                if let Some(path) = staged.identity_publisher {
                    identity_publisher_installed = true;
                    identity_publisher_path = Some(path);
                }
            }
            Err(e) => tracing::warn!(target: "session.profile",
                "Failed to stage sandbox config for {}: {e:#}", agent_selection.tool),
        }
    }

    // Add extra_volumes from config (host:container format)
    // Also collect container paths to filter conflicting volume_ignores later
    tracing::debug!(target: "session.profile",
        "extra_volumes from config: {:?}",
        sandbox_config.extra_volumes
    );
    let mut extra_volume_container_paths: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for volume in extra_volumes {
        tracing::info!(target: "session.profile",
            "Mounting extra volume: {} -> {} (ro: {})",
            volume.host_path,
            volume.container_path,
            volume.read_only
        );
        extra_volume_container_paths.insert(volume.container_path.clone());
        volumes.push(volume);
    }

    // Drop duplicates (a glob can match the same dir under overlapping bases) and
    // filter conflicts with extra_volumes, which take precedence over
    // volume_ignores. Conflicts: exact match, ignore is a parent of an extra, or
    // ignore sits inside an extra.
    let mut seen_ignore = std::collections::HashSet::new();
    let expanded_ignore_paths: Vec<String> = resolved_ignore_paths
        .into_iter()
        .filter(|path| seen_ignore.insert(path.clone()))
        .filter(|path| {
            !extra_volume_container_paths.iter().any(|extra_path| {
                path == extra_path
                    || extra_path.starts_with(&format!("{}/", path))
                    || path.starts_with(&format!("{}/", extra_path))
            })
        })
        .collect();

    let named_ignore_volumes_authoritative = mount_resolve == MountResolve::Resolved;

    // Route by strategy: anonymous volumes are the default; named volumes fix VirtioFS on macOS.
    let (anonymous_volumes, named_ignore_volumes): (Vec<String>, Vec<NamedVolumeMount>) =
        match sandbox_config.volume_ignores_strategy {
            VolumeIgnoresStrategy::Anonymous => (expanded_ignore_paths, vec![]),
            VolumeIgnoresStrategy::Named => {
                let named = expanded_ignore_paths
                    .into_iter()
                    .map(|container_path| NamedVolumeMount {
                        volume_name: named_volume_for(instance_id, &container_path),
                        container_path,
                    })
                    .collect();
                (vec![], named)
            }
        };

    // Deduplicate volumes by container_path (last writer wins, so extra_volumes
    // from user config override automatic mounts).
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(volumes.len());
    for vol in volumes.into_iter().rev() {
        if seen.insert(vol.container_path.clone()) {
            deduped.push(vol);
        } else {
            tracing::debug!(target: "session.profile", "Dropping duplicate mount for {}", vol.container_path);
        }
    }
    deduped.reverse();

    if plugin_sidecar_publisher {
        let candidate = ContainerConfig {
            volumes: deduped.clone(),
            environment: environment.clone(),
            ..ContainerConfig::default()
        };
        identity_publisher_installed = candidate.uses_default_container_home()
            && identity_output_path
                .as_ref()
                .is_some_and(|(host, container)| {
                    candidate.path_is_mounted(host, Path::new(container), true)
                });
    } else if identity_publisher_installed {
        let candidate = ContainerConfig {
            volumes: deduped.clone(),
            environment: environment.clone(),
            ..ContainerConfig::default()
        };
        identity_publisher_installed = candidate.uses_default_container_home()
            && identity_publisher_path
                .as_ref()
                .is_some_and(|(host, container)| {
                    candidate.path_is_mounted(host, Path::new(container), false)
                })
            && identity_output_path
                .as_ref()
                .is_some_and(|(host, container)| {
                    candidate.path_is_mounted(host, Path::new(container), true)
                });
    }

    Ok(Some(ContainerConfig {
        working_dir: workspace_path,
        volumes: deduped,
        anonymous_volumes,
        named_ignore_volumes,
        named_ignore_volumes_authoritative,
        environment,
        cpu_limit: sandbox_config.cpu_limit.clone(),
        memory_limit: sandbox_config.memory_limit.clone(),
        cgroup_parent: None,
        port_mappings: sandbox_config
            .port_mappings
            .iter()
            .filter(
                |mapping| match crate::session::validate_port_mapping_format(mapping) {
                    Ok(()) => true,
                    Err(reason) => {
                        tracing::warn!(
                            target: "session.profile",
                            "Ignoring sandbox.port_mappings entry {mapping:?}: {reason}"
                        );
                        false
                    }
                },
            )
            .cloned()
            .collect(),
        network: sanitize_network(sandbox_config.network.as_deref()),
        selinux_relabel: sandbox_config.selinux_relabel,
        identity_publisher_installed,
        shared_credential_mounts,
        unmounted_credential_targets,
        agent_tool: agent_identity(agent_selection.tool, config_tool),
        workspace_root_identity: None,
        run_policy: RunPolicy {
            privileged: sandbox_config.privileged,
            cap_add: sandbox_config.cap_add.clone(),
            cap_drop: sandbox_config.cap_drop.clone(),
            security_opt: sandbox_config.security_opt.clone(),
            extra_run_args: sandbox_config.extra_run_args.clone(),
        },
    }))
}

/// Normalize the configured `sandbox.network` into the value passed to
/// `--network`. Unset and `bridge` both map to `None` (runtime default, no
/// flag); `none` is canonicalized to lowercase. Anything the settings
/// validator rejects (`host`, namespace-sharing forms like `container:` and
/// `ns:`, malformed names) is dropped with a warning here too, because
/// repo/profile TOML is only type-checked, not value-validated (a repo config
/// could set it directly, the concern raised in #2706). Valid named networks
/// pass through verbatim.
fn sanitize_network(network: Option<&str>) -> Option<String> {
    let value = network.map(str::trim).filter(|v| !v.is_empty())?;
    if value.eq_ignore_ascii_case("bridge") {
        return None;
    }
    if value.eq_ignore_ascii_case("host") {
        tracing::warn!(
            target: "session.profile",
            "Ignoring sandbox.network = \"host\": host network mode defeats sandbox isolation"
        );
        return None;
    }
    // Canonicalize the reserved keyword so a "None"/"NONE" config value still
    // emits the runtime's lowercase `none` mode rather than a nonexistent
    // network name. Named networks keep their original case (they are
    // user-defined and case-sensitive).
    if value.eq_ignore_ascii_case("none") {
        return Some("none".to_string());
    }
    if let Err(reason) = crate::session::validate_network_format(value) {
        tracing::warn!(
            target: "session.profile",
            "Ignoring sandbox.network = {value:?}: {reason}"
        );
        return None;
    }
    Some(value.to_string())
}

/// Find the longest common ancestor path of two absolute paths.
fn common_ancestor(a: &Path, b: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    let mut a_components = a.components();
    let mut b_components = b.components();
    loop {
        match (a_components.next(), b_components.next()) {
            (Some(ac), Some(bc)) if ac == bc => result.push(ac),
            _ => break,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::RuntimeKind;
    use crate::hooks::test_support::BaseGuard;
    use std::fs;
    use tempfile::TempDir;

    fn build_container_config(
        project_path_str: &str,
        sandbox_info: &SandboxInfo,
        agent_selection: ContainerAgentSelection<'_>,
        yolo: SandboxYolo,
        instance_id: &str,
        workspace_info: Option<&crate::session::WorkspaceInfo>,
        profile: &str,
    ) -> Result<ContainerConfig> {
        let launch_config = crate::session::storage::local_launch_configuration(
            &crate::session::config::effective_profile(profile),
            Path::new(project_path_str),
        );
        super::build_container_config(
            project_path_str,
            sandbox_info,
            agent_selection,
            yolo,
            instance_id,
            workspace_info,
            &launch_config,
            ConfigPass::Build,
        )
        .map(Option::unwrap)
    }

    struct IsolatedHome {
        _home: crate::session::test_support::HomeGuard,
        _home_dir: TempDir,
        _base_dir: TempDir,
        _base: BaseGuard,
    }

    impl IsolatedHome {
        fn new() -> Self {
            let (base, _, base_dir) = BaseGuard::ready();
            let home = TempDir::new().unwrap();
            fs::create_dir_all(home.path().join(".local/share")).unwrap();
            let home_guard = crate::session::test_support::isolate_home(home.path());
            Self {
                _home: home_guard,
                _home_dir: home,
                _base_dir: base_dir,
                _base: base,
            }
        }
    }

    /// `build_container_config` with the arguments these tests rarely vary.
    struct Build<'a> {
        tool: &'a str,
        instance: &'a str,
        profile: &'a str,
    }

    impl<'a> Build<'a> {
        fn new(tool: &'a str) -> Self {
            Self {
                tool,
                instance: "test-instance-id",
                profile: "",
            }
        }

        fn profile(mut self, profile: &'a str) -> Self {
            self.profile = profile;
            self
        }

        #[cfg(target_os = "linux")]
        fn instance(mut self, instance: &'a str) -> Self {
            self.instance = instance;
            self
        }

        fn run(self, project: &Path) -> Result<ContainerConfig> {
            build_container_config(
                project.to_str().unwrap(),
                &build_minimal_sandbox_info(),
                ContainerAgentSelection::new(self.tool, None),
                SandboxYolo::default(),
                self.instance,
                None,
                self.profile,
            )
        }
    }

    /// Every sandbox mounts the plugin socket directory read-only at a fixed path, so a plugin
    /// installed later still reaches running containers.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn every_sandbox_mounts_the_plugin_mcp_socket_dir_read_only() {
        use crate::session::mcp::plugin_socket::{CONTAINER_DIR, FORWARDER_FILE};

        let _home = IsolatedHome::new();
        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let config = Build::new("claude")
            .instance("pluginmcpmount01")
            .run(project_dir.path())
            .unwrap();

        let mounts: Vec<_> = config
            .volumes
            .iter()
            .filter(|v| v.container_path == CONTAINER_DIR)
            .collect();
        let [mount] = mounts.as_slice() else {
            panic!("one plugin MCP mount expected: {:?}", config.volumes);
        };
        assert!(mount.read_only);
        let host = std::path::Path::new(&mount.host_path);
        assert_eq!(
            host,
            std::fs::canonicalize(crate::session::get_app_dir().unwrap())
                .unwrap()
                .join("plugin-mcp"),
            "the real path under the app dir"
        );
        assert!(
            host.is_dir(),
            "the mounted directory exists before any daemon"
        );
        assert!(
            !host.join(FORWARDER_FILE).exists(),
            "only a daemon that binds the socket writes the forwarder"
        );
    }

    /// The extension read must go through the anchored walk, not a stat of the
    /// pathname followed by a second open of it. With `agent/extensions`
    /// swapped for a link to a directory that already holds the current
    /// extension, the check-then-open shape stats the host copy through the
    /// link, finds it equal, and reports success without ever looking inside
    /// the bind; the walk refuses the linked component instead, and the write
    /// behind it fails closed.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn install_pi_sandbox_extension_refuses_a_linked_parent() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("pi-sandbox");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("aoe-session-id.js"),
            crate::session::instance::SESSION_IDENTITY_EXTENSION,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("agent")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("agent").join("extensions")).unwrap();

        assert!(
            install_pi_sandbox_extension_at(&root).is_err(),
            "a linked parent must fail the install, not read the host copy through it"
        );
        let outside_entries: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            outside_entries.len(),
            1,
            "nothing may be written through the link: {outside_entries:?}"
        );
    }

    #[test]
    fn sanitize_network_rejects_host() {
        assert_eq!(sanitize_network(Some("host")), None);
        assert_eq!(sanitize_network(Some("Host")), None);
    }

    #[test]
    fn sanitize_network_rejects_namespace_sharing_forms() {
        // Repo/profile TOML is only type-checked, so `container:` (Docker) and
        // `ns:` (Podman) must be rejected here, not just by the settings
        // validator: either shares another namespace's network stack.
        assert_eq!(sanitize_network(Some("container:abc")), None);
        assert_eq!(sanitize_network(Some("ns:/var/run/netns/x")), None);
        assert_eq!(sanitize_network(Some("has space")), None);
    }

    #[test]
    fn sanitize_network_passes_through_none_and_named() {
        assert_eq!(sanitize_network(Some("none")), Some("none".to_string()));
        assert_eq!(
            sanitize_network(Some(" egress-proxy ")),
            Some("egress-proxy".to_string())
        );
    }

    // --- compute_volume_paths tests ---

    fn setup_regular_repo() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();

        // Create initial commit so HEAD is valid
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "Initial", &tree, &[])
            .unwrap();

        let repo_path = dir.path().to_path_buf();
        (dir, repo_path)
    }

    fn setup_bare_repo_with_worktree() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        setup_bare_repo_with_named_worktree("main")
    }

    fn setup_bare_repo_with_named_worktree(
        name: &str,
    ) -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let bare_path = dir.path().join(".bare");

        // Create bare repository
        let repo = git2::Repository::init_bare(&bare_path).unwrap();

        // Create initial commit
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "Initial", &tree, &[])
            .unwrap();

        // Create .git file pointing to bare repo
        std::fs::write(dir.path().join(".git"), "gitdir: ./.bare\n").unwrap();

        // Create worktree
        let worktree_path = dir.path().join(name);
        let output = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "--detach",
                worktree_path.to_str().unwrap(),
                "HEAD",
            ])
            .current_dir(&bare_path)
            .output()
            .expect("run git worktree add");
        assert!(
            output.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let main_repo_path = dir.path().to_path_buf();
        (dir, main_repo_path, worktree_path)
    }

    #[test]
    fn git_exec_surface_overlays_only_touch_covered_git_dirs() {
        let (_dir, main) = setup_regular_repo();
        let worktree = main.with_file_name(format!(
            "{}-wt",
            main.file_name().unwrap().to_string_lossy()
        ));
        let status = std::process::Command::new("git")
            .args(["worktree", "add", "-b", "wt", worktree.to_str().unwrap()])
            .current_dir(&main)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_dir_all(main.join(".git/hooks")).ok();
        let admin = std::fs::read_dir(main.join(".git/worktrees"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();

        // A preflight creates nothing, even where an overlay is due.
        let covered = [VolumeMount {
            host_path: main.to_string_lossy().to_string(),
            container_path: "/workspace/main".into(),
            read_only: false,
        }];
        git_exec_surface_overlays(&covered, &[], false).unwrap();
        assert!(!main.join(".git/hooks").exists());
        assert!(!main.join(".git/config.worktree").exists());
        // A dangling link where a directory is due fails there too.
        std::os::unix::fs::symlink("missing", main.join(".git/hooks")).unwrap();
        assert!(git_exec_surface_overlays(&covered, &[], false).is_err());
        std::fs::remove_file(main.join(".git/hooks")).unwrap();

        // Only the worktree is mounted: its main repo's `.git` has no overlay,
        // so nothing may be created there.
        let volumes = vec![VolumeMount {
            host_path: worktree.to_string_lossy().to_string(),
            container_path: "/workspace/wt".into(),
            read_only: false,
        }];
        git_exec_surface_overlays(&volumes, std::slice::from_ref(&worktree), true).unwrap();
        assert!(!main.join(".git/hooks").exists());
        assert!(!main.join(".git/config.worktree").exists());
        assert!(!admin.join("config.worktree").exists());

        // A covered `config.worktree` that already exists keeps its content.
        let volumes = vec![VolumeMount {
            host_path: main.to_string_lossy().to_string(),
            container_path: "/workspace/main".into(),
            read_only: false,
        }];
        std::fs::write(main.join(".git/config.worktree"), "[core]\n").unwrap();
        git_exec_surface_overlays(&volumes, &[], true).unwrap();
        assert_eq!(
            std::fs::read_to_string(main.join(".git/config.worktree")).unwrap(),
            "[core]\n"
        );
    }

    #[test]
    fn git_exec_surface_overlays_cover_config_pointers_and_worktree_config() {
        let overlays_of = |volumes: &[VolumeMount], repos: &[PathBuf]| {
            let overlays = git_exec_surface_overlays(volumes, repos, true).unwrap();
            assert!(overlays.iter().all(|o| o.read_only));
            let mut got: Vec<String> = overlays.into_iter().map(|o| o.container_path).collect();
            got.sort();
            got
        };
        let expect = |base: &str, names: &[&str]| {
            let mut v: Vec<String> = names.iter().map(|n| format!("{base}/{n}")).collect();
            v.sort();
            v
        };
        let main_files = ["config", "config.worktree", "hooks"];

        // Plain repo; missing hooks and config.worktree are created to be overlaid.
        let (_dir, repo_path) = setup_regular_repo();
        std::fs::remove_dir_all(repo_path.join(".git/hooks")).ok();
        let (volumes, _) = compute_volume_paths(&repo_path, repo_path.to_str().unwrap()).unwrap();
        let name = repo_path.file_name().unwrap().to_string_lossy();
        assert_eq!(
            overlays_of(&volumes, &[]),
            expect(&format!("/workspace/{name}/.git"), &main_files)
        );
        assert!(repo_path.join(".git/hooks").is_dir());
        assert!(repo_path.join(".git/config.worktree").is_file());

        // Bare layout: the worktree's `.git` is a writable pointer file, so the
        // file, the admin dir's pointers and its config.worktree are overlaid.
        let (_bare_dir, bare_root, worktree) = setup_bare_repo_with_worktree();
        let (volumes, _) = compute_volume_paths(&worktree, worktree.to_str().unwrap()).unwrap();
        let repo = git2::Repository::open(&worktree).unwrap();
        let root = bare_root.canonicalize().unwrap();
        let rel = |p: &Path| {
            p.canonicalize()
                .unwrap()
                .strip_prefix(&root)
                .unwrap()
                .to_owned()
        };
        let (common, admin) = (rel(repo.commondir()), rel(repo.path()));
        let wt = rel(&worktree);
        let base = format!(
            "/workspace/{}",
            bare_root.file_name().unwrap().to_string_lossy()
        );
        let mut want = expect(&format!("{base}/{}", common.display()), &main_files);
        want.extend(expect(
            &format!("{base}/{}", admin.display()),
            &["config.worktree", "commondir", "gitdir"],
        ));
        want.push(format!("{base}/{}/.git", wt.display()));
        want.push(format!("{base}/.git"));
        want.sort();
        assert_eq!(overlays_of(&volumes, std::slice::from_ref(&worktree)), want);

        // The bare-backed root's own `.git` pointer is protected too.
        let mut root_want = expect(&format!("{base}/{}", common.display()), &main_files);
        root_want.push(format!("{base}/.git"));
        root_want.sort();
        assert_eq!(overlays_of(&volumes, &[]), root_want);

        // A repo a workspace mount covers without a volume of its own.
        let ws = TempDir::new().unwrap();
        let nested = ws.path().join("main-repo");
        git2::Repository::init(&nested).unwrap();
        let volumes = vec![VolumeMount {
            host_path: ws.path().to_string_lossy().to_string(),
            container_path: "/workspace/ws".into(),
            read_only: false,
        }];
        assert!(overlays_of(&volumes, &[]).is_empty());
        assert_eq!(
            overlays_of(&volumes, &[nested]),
            expect("/workspace/ws/main-repo/.git", &main_files)
        );
    }

    #[test]
    fn test_compute_volume_paths_subdir_of_ancestor_repo_not_mounted() {
        // Simulates the scenario from GitHub issue #375: a user has a git repo at
        // their home directory (e.g., for dotfile management) and sets their project
        // path to a non-git subdirectory like ~/playground. Without the guard,
        // git2::Repository::discover walks up and finds the ancestor repo, causing
        // the entire parent (home directory) to be mounted into the container.
        let dir = TempDir::new().unwrap();

        // Create a git repo at the "parent" (simulating ~/  with dotfile management)
        let _repo = git2::Repository::init(dir.path()).unwrap();

        // Create a subdirectory that is NOT its own git repo (simulating ~/playground)
        let subdir = dir.path().join("playground");
        fs::create_dir_all(&subdir).unwrap();

        let project_path_str = subdir.to_str().unwrap();

        let (volumes, working_dir) = compute_volume_paths(&subdir, project_path_str).unwrap();

        assert_eq!(volumes.len(), 1);
        // The subdirectory should be mounted directly, NOT the parent repo
        assert_eq!(
            volumes[0].host_path,
            subdir.to_string_lossy().to_string(),
            "Should mount the subdirectory itself, not the ancestor git repo"
        );
        assert_eq!(volumes[0].container_path, working_dir);
        assert_eq!(volumes[0].container_path, "/workspace/playground");
    }

    /// A worktree nested deeper than its main repo (repo at `/scm/my-repo`,
    /// worktree at `/scm/worktrees/my-repo/1`) keeps its relative depth in the
    /// container, so the `.git` file's relative gitdir still resolves.
    #[test]
    fn test_compute_volume_paths_non_bare_worktree_nested_layout() {
        // Simulates a host layout where the worktree is nested deeper than the
        // main repo relative to their common ancestor (e.g., repo at
        // /scm/my-repo and worktree at /scm/worktrees/my-repo/1).
        let dir = TempDir::new().unwrap();
        let repo_path = dir.path().join("my-repo");
        fs::create_dir_all(&repo_path).unwrap();
        let repo = git2::Repository::init(&repo_path).unwrap();
        {
            let mut index = repo.index().unwrap();
            let oid = index.write_tree().unwrap();
            let sig = git2::Signature::now("test", "test@test.com").unwrap();
            let tree = repo.find_tree(oid).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }

        let worktrees_dir = dir.path().join("worktrees").join("my-repo");
        fs::create_dir_all(&worktrees_dir).unwrap();
        let worktree_path = worktrees_dir.join("1");

        let head = repo.head().unwrap().peel_to_commit().unwrap().id();
        repo.branch("wt-branch", &repo.find_commit(head).unwrap(), false)
            .unwrap();
        drop(repo);

        let output = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "wt-branch",
            ])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        if !output.status.success() {
            return;
        }

        // AoE's create_worktree rewrites .git to a relative gitdir; calling git
        // directly does not, so replicate it.
        let git_file = worktree_path.join(".git");
        let content = fs::read_to_string(&git_file).unwrap();
        let abs_path = content
            .lines()
            .find_map(|l| l.strip_prefix("gitdir:").map(str::trim))
            .unwrap();
        if Path::new(abs_path).is_absolute() {
            let wt_canon = worktree_path.canonicalize().unwrap();
            let gitdir_canon = Path::new(abs_path).canonicalize().unwrap();
            if let Some(rel) = crate::git::GitWorktree::diff_paths(&gitdir_canon, &wt_canon) {
                fs::write(&git_file, format!("gitdir: {}\n", rel.display())).unwrap();
            }
        }

        let project_path_str = worktree_path.to_str().unwrap();
        let (volumes, working_dir) =
            compute_volume_paths(&worktree_path, project_path_str).unwrap();

        assert_eq!(volumes.len(), 2);

        // The container paths must preserve relative depth so the .git file's
        // relative gitdir path resolves correctly.
        let repo_canon = repo_path.canonicalize().unwrap();
        let wt_canon = worktree_path.canonicalize().unwrap();
        let common = common_ancestor(&repo_canon, &wt_canon);
        let expected_repo = format!(
            "/workspace/{}",
            repo_canon.strip_prefix(&common).unwrap().display()
        );
        let expected_wt = format!(
            "/workspace/{}",
            wt_canon.strip_prefix(&common).unwrap().display()
        );

        assert_eq!(volumes[0].container_path, expected_repo);
        assert_eq!(volumes[1].container_path, expected_wt);
        assert_eq!(working_dir, expected_wt);

        // Verify the .git file's relative path resolves correctly in the
        // container layout.
        let content = fs::read_to_string(&git_file).unwrap();
        let gitdir_rel = content
            .lines()
            .find_map(|l| l.strip_prefix("gitdir:").map(str::trim))
            .unwrap();

        let resolved = PathBuf::from(&working_dir).join(gitdir_rel);

        // Normalize the path (resolve .. components)
        let mut normalized = Vec::new();
        for component in resolved.components() {
            match component {
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                c => normalized.push(c.as_os_str().to_owned()),
            }
        }
        let normalized: PathBuf = normalized.iter().collect();

        // Should land inside the main repo's .git/worktrees/ directory
        assert!(
            normalized
                .to_string_lossy()
                .starts_with(&volumes[0].container_path),
            "Resolved gitdir path '{}' should start with main repo container path '{}'",
            normalized.display(),
            volumes[0].container_path
        );
    }

    // --- sandbox config tests ---

    fn sync_fixture(
        host: &Path,
        sandbox: &Path,
        files: &[&str],
        seeds: &[(&str, &str)],
        directories: &[&str],
        preserved: &[&str],
    ) -> Result<()> {
        fs::create_dir_all(sandbox)?;
        let mount = agent_config_mounts()
            .iter()
            .find(|mount| mount.tool_name == "claude")
            .unwrap();
        let boundary = NativeStateBoundary::for_fixture(host, sandbox, mount)?;
        sync_agent_config(
            host,
            sandbox,
            files,
            seeds,
            directories,
            preserved,
            &boundary,
            None,
        )
    }
    fn certify_fixture_content(path: &Path, role: &str) -> Result<()> {
        fs::create_dir_all(path)?;
        let instance = path.file_name().and_then(|value| value.to_str()).unwrap();
        crate::migrations::v033_isolate_sandbox_content::certify_test_content(
            &crate::session::get_app_dir()?,
            instance,
            path,
            &[role],
        )
    }
    fn prepare_owned_fixture(
        mount: &AgentConfigMount,
        home: &Path,
        instance: Option<&str>,
        fold: CredentialFold,
        session: &super::super::SessionConfig,
        workspace: &Path,
    ) -> Result<PathBuf> {
        prepare_owned_fixture_from(
            mount,
            home.join(&mount.host_rel),
            sandbox_dir_for(mount, home, instance)?,
            home,
            fold,
            session,
            workspace,
        )
    }
    fn prepare_owned_fixture_from(
        mount: &AgentConfigMount,
        host: PathBuf,
        sandbox: PathBuf,
        home: &Path,
        fold: CredentialFold,
        session: &super::super::SessionConfig,
        workspace: &Path,
    ) -> Result<PathBuf> {
        certify_fixture_content(&sandbox, &mount.container_suffix)?;
        super::prepare_sandbox_dir_from(
            mount, host, sandbox, home, fold, true, true, session, workspace,
        )
    }
    fn setup_host_dir(dir: &TempDir) -> std::path::PathBuf {
        let host = dir.path().join("host");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("auth.json"), r#"{"token":"abc"}"#).unwrap();
        fs::write(host.join("settings.json"), "{}").unwrap();
        fs::create_dir_all(host.join("subdir")).unwrap();
        fs::write(host.join("subdir").join("nested.txt"), "nested").unwrap();
        host
    }

    fn build_minimal_sandbox_info() -> crate::session::instance::SandboxInfo {
        crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        }
    }

    #[test]
    fn sync_copies_listed_files_and_dirs_only() {
        let dir = TempDir::new().unwrap();
        let host = setup_host_dir(&dir);
        fs::create_dir_all(host.join("plugins/lsp")).unwrap();
        fs::write(host.join("plugins/lsp/gopls.wasm"), "binary").unwrap();
        let real_skills = dir.path().join("real-skills");
        fs::create_dir_all(&real_skills).unwrap();
        fs::write(real_skills.join("skill.md"), "# Skill").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_skills, host.join("skills")).unwrap();
            std::os::unix::fs::symlink("/nonexistent/path", host.join("broken-link")).unwrap();
        }
        let sandbox = dir.path().join("sandbox");
        sync_fixture(
            &host,
            &sandbox,
            &["auth.json", "settings.json", "broken-link"],
            &[],
            &["plugins", "skills", "nonexistent"],
            &[],
        )
        .unwrap();
        assert!(sandbox.join("auth.json").exists());
        assert!(sandbox.join("settings.json").exists());
        assert_eq!(
            fs::read_to_string(sandbox.join("plugins/lsp/gopls.wasm")).unwrap(),
            "binary"
        );
        // Unlisted directories are skipped.
        assert!(!sandbox.join("subdir").exists());
        #[cfg(unix)]
        {
            // A symlinked directory is followed; a broken top-level link is skipped.
            assert_eq!(
                fs::read_to_string(sandbox.join("skills/skill.md")).unwrap(),
                "# Skill"
            );
            assert!(!sandbox.join("broken-link").exists());
        }
    }

    #[test]
    fn test_only_explicitly_selected_files_are_copied() {
        let dir = TempDir::new().unwrap();
        let host = setup_host_dir(&dir);
        let sandbox = dir.path().join("sandbox");

        sync_fixture(&host, &sandbox, &["settings.json"], &[], &[], &[]).unwrap();
        assert!(!sandbox.join("auth.json").exists());
        assert!(sandbox.join("settings.json").exists());
    }

    #[test]
    #[serial_test::serial]
    fn test_claude_store_never_carries_host_mcp_definitions() {
        const SECRET: &str = "s3cr3t-guard-value";
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let dir = TempDir::new().unwrap();
        let host = dir.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        fs::write(host.join(".credentials.json"), r#"{"claudeAiOauth":{}}"#).unwrap();
        fs::write(
            dir.path().join(".claude.json"),
            serde_json::json!({
                "hasCompletedOnboarding": false,
                "mcpServers": {
                    "stdio": {"command": "srv", "env": {"TOKEN": SECRET}},
                    "http": {"type": "http", "url": "https://x.invalid",
                             "headers": {"Authorization": SECRET}}
                }
            })
            .to_string(),
        )
        .unwrap();

        let mount = claude_mount_without_keychain();
        let sandbox = prepare_owned_fixture(
            &mount,
            dir.path(),
            Some("guardinstance"),
            CredentialFold::Freshest,
            &crate::session::config::SessionConfig::default(),
            dir.path(),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(sandbox.join(".claude.json")).unwrap(),
            r#"{"hasCompletedOnboarding":true}"#
        );
        assert!(sandbox.join("settings.json").exists());
        let mut pending = vec![sandbox.clone()];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            } else if let Ok(content) = fs::read_to_string(&path) {
                assert!(!content.contains("mcpServers"), "{}", path.display());
                assert!(!content.contains(SECRET), "{}", path.display());
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_opencode_mount_preserves_sqlite_db_across_prepares() {
        // Ownership receipts and preparation must use the same isolated app directory.
        let _app = crate::session::test_support::isolate_app_dir();
        let dir = TempDir::new().unwrap();
        let host = dir.path().join(".local/share/opencode");
        let sandbox = host.join(SANDBOX_SUBDIR);
        fs::create_dir_all(&host).unwrap();
        let mount = agent_config_mounts()
            .iter()
            .find(|m| m.tool_name == "opencode" && m.host_rel == ".local/share/opencode")
            .expect("opencode data-dir mount");
        let session = crate::session::config::SessionConfig::default();
        let owned = prepare_owned_fixture(
            mount,
            dir.path(),
            None,
            CredentialFold::Freshest,
            &session,
            dir.path(),
        )
        .unwrap();
        assert_eq!(owned, sandbox);

        // The agent creates native history only after its root is proven owned.
        let database = rusqlite::Connection::open(sandbox.join("opencode.db")).unwrap();
        database
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE history(session_id TEXT PRIMARY KEY, transcript TEXT);
             INSERT INTO history VALUES ('private-session', 'private-transcript');",
            )
            .unwrap();
        let db_bytes = fs::read(sandbox.join("opencode.db")).unwrap();
        let wal_bytes = fs::read(sandbox.join("opencode.db-wal")).unwrap();
        let shm_bytes = fs::read(sandbox.join("opencode.db-shm")).unwrap();

        // New declared host files force real refresh work on both calls. Do not
        // recertify the root: production preparation must retain its authority.
        for (file, contents) in [
            ("auth.json", r#"{"token":"first-refresh"}"#),
            ("mcp-auth.json", r#"{"refresh":2}"#),
        ] {
            fs::write(host.join(file), contents).unwrap();
            let out = super::prepare_sandbox_dir(
                mount,
                dir.path(),
                None,
                CredentialFold::Freshest,
                true,
                true,
                &session,
                dir.path(),
            )
            .unwrap();
            assert_eq!(out, sandbox);
            let copied: serde_json::Value =
                serde_json::from_slice(&fs::read(out.join(file)).unwrap()).unwrap();
            assert_eq!(
                copied,
                serde_json::from_str::<serde_json::Value>(contents).unwrap(),
                "declared host content must actually refresh"
            );
            assert!(
                out.join("opencode.db").exists(),
                "opencode.db must survive preparation (regression of #2605)"
            );
            assert_eq!(
                fs::read(out.join("opencode.db")).unwrap(),
                db_bytes,
                "opencode.db content must be untouched"
            );
            assert!(
                out.join("opencode.db-wal").exists(),
                "opencode.db-wal must survive"
            );
            assert_eq!(
                fs::read(out.join("opencode.db-wal")).unwrap(),
                wal_bytes,
                "uncheckpointed native history must be untouched"
            );
            assert!(
                out.join("opencode.db-shm").exists(),
                "opencode.db-shm must survive"
            );
            assert_eq!(
                fs::read(out.join("opencode.db-shm")).unwrap(),
                shm_bytes,
                "native SQLite shared memory must be untouched"
            );
        }
        let history: (String, String) = database
            .query_row("SELECT session_id, transcript FROM history", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(
            history,
            ("private-session".into(), "private-transcript".into())
        );
    }

    #[test]
    fn seed_files_are_written_once_and_lose_to_host_files() {
        let dir = TempDir::new().unwrap();
        let host = setup_host_dir(&dir);
        let sandbox = dir.path().join("sandbox");
        let seeds = [
            ("seed.json", r#"{"seeded":true}"#),
            // Same name as a host file: the host copy wins.
            ("auth.json", "seed-content"),
        ];
        sync_fixture(&host, &sandbox, &["auth.json"], &seeds, &[], &[]).unwrap();
        assert_eq!(
            fs::read_to_string(sandbox.join("seed.json")).unwrap(),
            r#"{"seeded":true}"#
        );
        assert_eq!(
            fs::read_to_string(sandbox.join("auth.json")).unwrap(),
            r#"{"token":"abc"}"#
        );

        // A re-sync keeps the container's edit to a seed.
        fs::write(sandbox.join("seed.json"), r#"{"modified":true}"#).unwrap();
        sync_fixture(&host, &sandbox, &["auth.json"], &seeds, &[], &[]).unwrap();
        assert_eq!(
            fs::read_to_string(sandbox.join("seed.json")).unwrap(),
            r#"{"modified":true}"#
        );
    }

    #[test]
    fn resync_refreshes_host_files_and_keeps_sandbox_owned_ones() {
        let dir = TempDir::new().unwrap();
        let host = setup_host_dir(&dir);
        let sandbox = dir.path().join("sandbox");
        fs::write(host.join("history.jsonl"), "host-entry\n").unwrap();
        let files = ["auth.json", "settings.json", "new_cred.json"];
        let sync = || sync_fixture(&host, &sandbox, &files, &[], &[], &["auth.json"]).unwrap();
        let read = |name: &str| fs::read_to_string(sandbox.join(name)).unwrap();

        // A preserved file is still seeded when the sandbox lacks it.
        sync();
        assert_eq!(read("auth.json"), r#"{"token":"abc"}"#);
        assert!(!sandbox.join("new_cred.json").exists());
        assert!(!sandbox.join("history.jsonl").exists());

        fs::write(sandbox.join("auth.json"), r#"{"token":"container"}"#).unwrap();
        fs::write(sandbox.join("history.jsonl"), "container-session-1\n").unwrap();
        fs::write(host.join("auth.json"), r#"{"token":"refreshed"}"#).unwrap();
        fs::write(host.join("settings.json"), "updated").unwrap();
        fs::write(host.join("new_cred.json"), "new").unwrap();
        sync();

        assert_eq!(read("settings.json"), "updated");
        assert_eq!(read("new_cred.json"), "new");
        assert_eq!(read("auth.json"), r#"{"token":"container"}"#);
        assert_eq!(read("history.jsonl"), "container-session-1\n");
    }

    // Config-referenced hook scripts must accompany the config into the sandbox.
    #[test]
    fn test_claude_mount_copies_hooks_alongside_settings() {
        let claude_mount = agent_config_mounts()
            .iter()
            .find(|m| m.tool_name == "claude")
            .expect("claude mount must exist");

        let dir = TempDir::new().unwrap();
        let host = dir.path().join("host");
        fs::create_dir_all(&host).unwrap();
        fs::write(
            host.join("settings.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"command":"~/.claude/hooks/secret-guard.sh"}]}]}}"#,
        )
        .unwrap();
        fs::create_dir_all(host.join("hooks")).unwrap();
        fs::write(host.join("hooks").join("secret-guard.sh"), "#!/bin/sh\n").unwrap();

        let sandbox = dir.path().join("sandbox");
        sync_fixture(
            &host,
            &sandbox,
            &claude_mount
                .copy_files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            &[],
            &claude_mount
                .copy_dirs
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            &claude_mount
                .preserve_files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )
        .unwrap();

        assert!(sandbox.join("settings.json").exists());
        assert!(
            sandbox.join("hooks").join("secret-guard.sh").exists(),
            "hook script referenced by settings.json must be copied into the sandbox"
        );
    }

    #[test]
    fn test_sandbox_skills_sync_requires_opt_in() {
        let dir = TempDir::new().unwrap();
        let app_dir = dir.path().join("app");
        crate::session::skills_model::create_skill(&app_dir, "shared", Some("d")).unwrap();
        for (index, (tool, role, expected)) in [
            ("claude", ".claude", true),
            ("gemini", ".gemini", true),
            ("opencode", ".config/opencode", true),
            ("opencode", ".local/share/opencode", false),
            ("kimi", ".kimi-code", true),
            ("prime-agent", ".prime/agent", true),
            ("codex", ".codex", false),
        ]
        .into_iter()
        .enumerate()
        {
            let sandbox = dir.path().join(format!("sandbox-{index}"));
            let mount = agent_config_mounts()
                .iter()
                .find(|mount| mount.tool_name == tool && mount.container_suffix == role)
                .unwrap();
            let skill = sandbox.join("skills/shared/SKILL.md");
            sync_managed_skills_into_sandbox(mount, &sandbox, &app_dir, false);
            assert!(!skill.exists(), "{tool} propagated without opt-in");
            sync_managed_skills_into_sandbox(mount, &sandbox, &app_dir, true);
            assert_eq!(skill.is_file(), expected, "{tool} at {role}");
        }
    }

    // --- credential freshness tests ---

    /// Fields in the order `serde_json` writes them back, so a fold that
    /// re-serializes a credential produces this string again.
    fn credential(expires_at: u64) -> String {
        crate::session::sandbox_login::claude::fixtures::credential(expires_at)
    }

    /// What Claude Code leaves behind when its credential fails to
    /// authenticate: both tokens emptied in place, the rest of the block kept.
    fn blanked_credential(expires_at: u64) -> String {
        crate::session::sandbox_login::claude::fixtures::blanked_credential(expires_at)
    }

    #[test]
    fn the_freshest_credential_wins_an_overwrite() {
        let claude = bundled_credential("claude").unwrap();
        let horizon_ms = u64::from(claude.declaration().max_days) * 24 * 60 * 60 * 1000;
        let far = credential(now_ms() + 2 * horizon_ms);
        let cases = [
            (credential(2000), credential(1000), false),
            (credential(1000), credential(2000), true),
            (credential(1000), credential(1000), false),
            (credential(1000), "not-json".into(), false),
            ("bad".into(), "also-bad".into(), true),
            ("not-json".into(), credential(1000), true),
            // A blanked file never outranks a credential however far its
            // leftover expiry reaches, and a credential always replaces it.
            (credential(1000), blanked_credential(9000), false),
            (blanked_credential(9000), credential(1000), true),
            // A planted far-future expiry never outranks a real one.
            (credential(now_ms()), far.clone(), false),
            (far, credential(now_ms()), true),
        ];
        for (existing, incoming, overwrite) in cases {
            assert_eq!(
                should_overwrite_credential(claude, &existing, &incoming),
                overwrite,
                "{existing} -> {incoming}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_unreadable_shared_file_is_never_overwritten() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        use std::os::unix::fs::PermissionsExt;
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        let mount = claude_mount_without_keychain();
        let store = host.join(SANDBOX_PRIVATE_SUBDIR).join("aaaaaaaaaaaaaaaa");
        let shared = host.join(SANDBOX_PRIVATE_SUBDIR).join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        // A failed sync is logged and the launch goes on; the file must be
        // left exactly as it was.
        let prepare = || {
            prepare_owned_fixture_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                CredentialFold::Freshest,
                &crate::session::config::SessionConfig::default(),
                home.path(),
            )
            .unwrap()
        };

        // Root reads a write-only file regardless, so the case cannot fail there.
        if !nix::unistd::geteuid().is_root() {
            fs::write(&shared, credential(5)).unwrap();
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o200)).unwrap();
            prepare();
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read_to_string(&shared).unwrap(), credential(5));
            fs::remove_file(&shared).unwrap();
        }

        // A preflight that would write the file changes neither it nor its mode.
        fs::write(&shared, "{}").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(
            store.join(".credentials.json"),
            credential(now_ms() + 3_600_000),
        )
        .unwrap();
        let source = (store.as_path(), false);
        check_shared_credential(
            &mount,
            &host,
            &store,
            source,
            CredentialFold::Freshest,
            true,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "{}");
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o644
        );
        fs::remove_file(&shared).unwrap();

        // A path that is not a plain file is not seeded over either.
        fs::create_dir(&shared).unwrap();
        prepare();
        assert!(shared.is_dir());
    }

    /// The Claude mount without its Keychain source, so a developer's own
    /// login never reaches the assertions on macOS.
    fn claude_mount_without_keychain() -> AgentConfigMount {
        let mut mount = agent_config_mounts()
            .iter()
            .find(|mount| mount.tool_name == "claude")
            .unwrap()
            .clone();
        mount.credential = mount
            .credential
            .map(|credential| &*Box::leak(Box::new(credential.without_keychain())));
        mount
    }

    #[test]
    fn workspace_workdir_uses_the_multi_repo_mount_layout() {
        let workspace = crate::session::WorkspaceInfo {
            branch: "main".into(),
            workspace_dir: "/home/u/ws".into(),
            repos: vec![crate::session::WorkspaceRepo {
                name: "repo".into(),
                source_path: "/mnt/repo".into(),
                branch: "main".into(),
                worktree_path: "/home/u/ws/repo".into(),
                main_repo_path: "/mnt/repo".into(),
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        };

        assert_eq!(
            container_workdir_for("/home/u/ws", None, Some(&workspace)),
            "/workspace/home/u/ws"
        );
        assert_eq!(
            container_workdir_for("/home/u/ws", Some("/pinned/workdir"), Some(&workspace)),
            "/pinned/workdir"
        );
    }

    #[test]
    #[serial_test::serial]
    fn shared_credential_follows_the_freshest_copy_across_starts() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        let mount = claude_mount_without_keychain();
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        let private = store.join(".credentials.json");
        let prepare = || {
            prepare_owned_fixture_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                CredentialFold::Freshest,
                &crate::session::config::SessionConfig::default(),
                home.path(),
            )
            .unwrap()
        };

        // Nothing to seed: the mount source still has to exist.
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "{}");
        assert!(!private.exists());

        // A host login reaches the shared file and never the store.
        fs::write(host.join(".credentials.json"), credential(100)).unwrap();
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(100));
        assert!(!private.exists());

        // A fresher host login is the host's own chain: seeding it again
        // would have the first side to refresh log the other out.
        fs::create_dir_all(store.join("projects")).unwrap();
        fs::write(host.join(".credentials.json"), credential(200)).unwrap();
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(100));

        // Nor does a stale host copy clobber a login made in a container.
        fs::write(host.join(".credentials.json"), credential(50)).unwrap();
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(100));

        // A private copy left by the v027 move is folded in and left for a
        // container that still mounts only the store.
        fs::write(&private, credential(300)).unwrap();
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(300));
        assert_eq!(fs::read_to_string(&private).unwrap(), credential(300));

        // The empty placeholder a runtime creates for the file mount is ignored.
        fs::write(&private, "").unwrap();
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(300));
    }

    #[test]
    #[serial_test::serial]
    fn a_merge_over_the_read_cap_keeps_the_shared_credential() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        let mount = claude_mount_without_keychain();
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        // Each input fits the cap; the subtree spliced into the siblings does not.
        let half = (STORE_FILE_READ_MAX as usize / 2) + 1024;
        let sibling = serde_json::json!({
            "claudeAiOauth": serde_json::from_str::<serde_json::Value>(&credential(100)).unwrap()["claudeAiOauth"],
            "mcpOAuth": "x".repeat(half),
        })
        .to_string();
        fs::create_dir_all(&root).unwrap();
        fs::write(&shared, &sibling).unwrap();
        let mut winner: serde_json::Value = serde_json::from_str(&credential(300)).unwrap();
        winner["claudeAiOauth"]["pad"] = "y".repeat(half).into();
        fs::write(store.join(".credentials.json"), winner.to_string()).unwrap();
        let prepare = || {
            prepare_owned_fixture_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                CredentialFold::Freshest,
                &crate::session::config::SessionConfig::default(),
                home.path(),
            )
            .unwrap()
        };
        prepare();
        assert_eq!(fs::read_to_string(&shared).unwrap(), sibling);

        // A file already over the cap is kept by the fold and the placeholder writer.
        fs::remove_file(store.join(".credentials.json")).unwrap();
        let oversized =
            serde_json::json!({ "mcpOAuth": "x".repeat(STORE_FILE_READ_MAX as usize) }).to_string();
        fs::write(&shared, &oversized).unwrap();
        prepare();
        ensure_shared_credential_file(&shared).unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), oversized);
    }

    /// A shared file that keeps no usable credential once the cap applies never
    /// hides a store's copy. The check and the come-up of a route that reads the
    /// shared file name the copy and the cap; another route starts. Either way
    /// both files keep their bytes.
    #[test]
    #[serial_test::serial]
    fn a_store_copy_the_shared_file_cannot_take_is_reported_not_shadowed() {
        use std::os::unix::fs::PermissionsExt;
        let half = (STORE_FILE_READ_MAX as usize / 2) + 1024;
        let siblings = serde_json::json!({ "mcpOAuth": "x".repeat(half) }).to_string();
        let mut login: serde_json::Value =
            serde_json::from_str(&credential(now_ms() + 3_600_000)).unwrap();
        login["claudeAiOauth"]["pad"] = "y".repeat(half).into();
        let login = login.to_string();
        let oversized =
            serde_json::json!({ "mcpOAuth": "x".repeat(STORE_FILE_READ_MAX as usize) }).to_string();
        let (siblings, oversized) = (siblings.as_bytes(), oversized.as_bytes());
        // (route reads the shared file, shared file, host login, store copy, refused);
        // `login` merges into `siblings` over the cap, though each is under it.
        // The last row's root takes no lock, so no shared file is made to mount.
        let rows = [
            (true, None, None, oversized, true),
            (false, None, None, oversized, false),
            (true, Some(siblings), Some(&login), oversized, true),
            (true, Some(oversized), Some(&login), oversized, true),
            (false, Some(oversized), Some(&login), oversized, false),
            (true, Some(&b"\xff"[..]), None, oversized, true),
            (true, Some(siblings), None, login.as_bytes(), true),
            (true, Some(oversized), None, login.as_bytes(), true),
            (true, None, None, oversized, false),
        ];
        for (row, (needs_shared, kept, host_login, stored, refused)) in rows.into_iter().enumerate()
        {
            let locked = row == rows.len() - 1;
            if locked && nix::unistd::geteuid().is_root() {
                continue;
            }
            let (_hook_guard, _, _application) = BaseGuard::ready();
            let home = TempDir::new().unwrap();
            let host = home.path().join(".claude");
            let root = host.join(SANDBOX_PRIVATE_SUBDIR);
            let store = root.join("aaaaaaaaaaaaaaaa");
            fs::create_dir_all(&store).unwrap();
            let shared = root.join(".credentials.json");
            kept.map_or(Ok(()), |content| fs::write(&shared, content))
                .unwrap();
            host_login
                .map_or(Ok(()), |content| {
                    fs::write(host.join(".credentials.json"), content)
                })
                .unwrap();
            let copy = store.join(".credentials.json");
            fs::write(&copy, stored).unwrap();
            certify_fixture_content(&store, ".claude").unwrap();
            let mount = claude_mount_without_keychain();
            let mode = |mode| fs::set_permissions(&root, fs::Permissions::from_mode(mode));
            mode(if locked { 0o500 } else { 0o700 }).unwrap();
            let (source, fold) = ((store.as_path(), false), CredentialFold::Freshest);
            let checked =
                check_shared_credential(&mount, &host, &store, source, fold, needs_shared);
            assert_eq!(checked.is_err(), refused, "{checked:?}");
            assert!(!shared.with_extension("lock").exists());
            if locked {
                // The sync only warns: nothing to mount, so nothing is hidden.
                let name = ".credentials.json";
                let synced = sync_shared_credential(&mount, &host, &store, name, fold, true);
                assert!(!synced.unwrap_err().is::<HiddenCredentialCopy>());
                mode(0o700).unwrap();
                continue;
            }
            let result = super::prepare_sandbox_dir_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                CredentialFold::Freshest,
                needs_shared,
                true,
                &crate::session::config::SessionConfig::default(),
                home.path(),
            );
            if refused {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&copy.display().to_string()), "{error}");
                assert!(error.contains(&STORE_FILE_READ_MAX.to_string()), "{error}");
                assert_eq!(fs::read(&shared).ok().as_deref(), kept);
            } else {
                result.unwrap();
                assert!(!shadowed_copy_is_folded(&root, &store, ".credentials.json"));
                assert!(kept.is_none() || fs::read(&shared).ok().as_deref() == kept);
            }
            assert_eq!(fs::read(&copy).unwrap(), stored);
        }
    }

    // Linux never consults the real macOS Keychain during a HostSeed build.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn credential_preflight_checks_the_authorized_winning_bind() {
        let _home = IsolatedHome::new();
        let home = dirs::home_dir().unwrap();
        let project = TempDir::new().unwrap();
        git2::Repository::init(project.path()).unwrap();
        let id = "credential-bind-case";
        let root = home.join(".claude").join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join(id);
        fs::create_dir_all(&store).unwrap();
        certify_fixture_content(&store, ".claude").unwrap();
        let name = ".credentials.json";
        let target = "/root/.claude/.credentials.json";
        let shared = root.join(name);
        let private = store.join(name);
        let explicit = root.join("explicit.json");
        let alias = root.join("alias.json");
        let login = credential(now_ms() + 3_600_000);
        let explicit_login = credential(now_ms() + 7_200_000);
        let oversized = "x".repeat(STORE_FILE_READ_MAX as usize + 1);
        fs::write(&shared, &oversized).unwrap();
        fs::write(&private, &login).unwrap();
        fs::write(&explicit, &explicit_login).unwrap();
        std::os::unix::fs::symlink(&shared, &alias).unwrap();
        let bind = |source: &Path| format!("{}:{target}:ro", source.display());
        let repo = project.path().join(".agent-of-empires");
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            repo.join("config.toml"),
            format!(
                "[sandbox]\nmemory_limit = \"1g\"\nextra_volumes = [{:?}]\n",
                bind(&explicit)
            ),
        )
        .unwrap();
        let build = |extras, pass| {
            crate::session::config::update_config(|config| {
                config.sandbox.extra_volumes = extras;
                config.sandbox.shared_credential = SharedCredentialMode::HostSeed;
            })
            .unwrap();
            let profile = crate::session::config::effective_profile("");
            let config =
                crate::session::storage::local_launch_configuration(&profile, project.path());
            super::build_container_config(
                project.path().to_str().unwrap(),
                &build_minimal_sandbox_info(),
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                id,
                None,
                &config,
                pass,
            )
        };
        let check = ConfigPass::Check { legacy_store: None };
        for extras in [
            vec![],
            vec![bind(&explicit), bind(&shared)],
            vec![bind(&alias)],
        ] {
            let Err(error) = build(extras, check) else {
                panic!("the winning shared credential should refuse the launch");
            };
            assert!(error.is::<HiddenCredentialCopy>(), "{error:#}");
        }
        let extras = vec![bind(&shared), bind(&explicit)];
        assert!(build(extras.clone(), check).unwrap().is_none());
        assert!(!shared.with_extension("lock").exists());
        let config = build(extras, ConfigPass::Build).unwrap().unwrap();
        assert!(config.path_is_mounted(&explicit, Path::new(target), false));
        let planned = [
            crate::migrations::v033_isolate_sandbox_content::ContentRoot {
                path: store.clone(),
                host: home.join(".claude"),
                roles: vec![".claude".to_string()],
            },
        ];
        place_shadowed_credential_mountpoints(&config, &planned);
        assert_eq!(fs::read_to_string(&shared).unwrap(), oversized);
        assert_eq!(fs::read_to_string(&private).unwrap(), login);
        assert_eq!(fs::read_to_string(&explicit).unwrap(), explicit_login);
        let lock = shared.with_extension("lock");
        assert!(lock.is_file());

        // Even a successful fold must preserve the target under an explicit bind.
        fs::write(&shared, credential(1)).unwrap();
        let config = build(vec![bind(&explicit)], ConfigPass::Build)
            .unwrap()
            .unwrap();
        assert!(config.path_is_mounted(&explicit, Path::new(target), false));
        place_shadowed_credential_mountpoints(&config, &planned);
        assert_eq!(fs::read_to_string(&private).unwrap(), login);
        assert_eq!(fs::read_to_string(&explicit).unwrap(), explicit_login);
        assert_eq!(fs::read_to_string(&shared).unwrap(), login);

        // The private file itself may be the explicit source.
        let config = build(vec![bind(&private)], ConfigPass::Build)
            .unwrap()
            .unwrap();
        assert!(config.path_is_mounted(&private, Path::new(target), false));
        place_shadowed_credential_mountpoints(&config, &planned);
        assert_eq!(fs::read_to_string(&private).unwrap(), login);
        assert_eq!(fs::read_to_string(&explicit).unwrap(), explicit_login);
        assert_eq!(fs::read_to_string(&shared).unwrap(), login);
    }

    #[test]
    fn a_read_past_the_cap_is_oversized_though_the_file_was_under_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".credentials.json");
        fs::write(&path, "{}").unwrap();
        let grown = vec![b' '; STORE_FILE_READ_MAX as usize + 1];
        assert_eq!(
            classify_credential_read(&path, Some(grown)).unwrap(),
            CredentialRead::Oversized
        );
    }

    #[test]
    #[serial_test::serial]
    fn off_a_come_up_the_fold_only_seeds() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        let mount = claude_mount_without_keychain();
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        let prepare = |fold| {
            prepare_owned_fixture_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                fold,
                &crate::session::config::SessionConfig::default(),
                home.path(),
            )
            .unwrap()
        };

        // A file holding no usable credential is seeded from the host.
        fs::write(host.join(".credentials.json"), credential(100)).unwrap();
        for unusable in ["", "{}", "not json"] {
            fs::write(&shared, unusable).unwrap();
            prepare(CredentialFold::SeedOnly);
            assert_eq!(
                fs::read_to_string(&shared).unwrap(),
                credential(100),
                "{unusable:?}"
            );
        }

        // A fresher copy in the store, a sandbox chain of its own, waits for
        // a come-up; a fresher host login never replaces what the file holds.
        fs::write(host.join(".credentials.json"), credential(300)).unwrap();
        fs::write(store.join(".credentials.json"), credential(200)).unwrap();
        prepare(CredentialFold::SeedOnly);
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(100));
        prepare(CredentialFold::Freshest);
        assert_eq!(fs::read_to_string(&shared).unwrap(), credential(200));
    }

    #[test]
    #[serial_test::serial]
    fn separate_login_never_folds_a_candidate_into_the_shared_file() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        let mount = claude_mount_without_keychain();
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        let private = store.join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        let held = crate::session::sandbox_login::claude::fixtures::beside_other_data();
        // (case, shared file before, expected after)
        let cases = [
            ("never seeds from the host", None, "{}".to_string()),
            (
                "leaves a blanked file blank",
                Some(blanked_credential(900)),
                blanked_credential(900),
            ),
            (
                "leaves an existing credential untouched",
                Some(held.clone()),
                held,
            ),
        ];
        for (case, before, expected) in cases {
            for fold in [CredentialFold::Freshest, CredentialFold::SeedOnly] {
                fs::write(host.join(".credentials.json"), credential(5000)).unwrap();
                fs::write(&private, credential(4000)).unwrap();
                match &before {
                    Some(content) => fs::write(&shared, content).unwrap(),
                    None => {
                        crate::session::test_support::remove_fixture_file_if_present(&shared);
                    }
                }
                prepare_owned_fixture_from(
                    &mount,
                    host.clone(),
                    store.clone(),
                    home.path(),
                    fold.under(SharedCredentialMode::SeparateLogin),
                    &crate::session::config::SessionConfig::default(),
                    home.path(),
                )
                .unwrap();
                assert_eq!(
                    fs::read_to_string(&shared).unwrap(),
                    expected,
                    "{case} ({fold:?})"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn host_seed_is_the_default_and_still_seeds_from_the_host() {
        let (_hook_guard, _, _application) = BaseGuard::ready();
        let default_mode = crate::session::config::SandboxConfig::default().shared_credential;
        assert_eq!(default_mode, SharedCredentialMode::HostSeed);
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        let mount = claude_mount_without_keychain();
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        fs::write(host.join(".credentials.json"), credential(100)).unwrap();
        for fold in [CredentialFold::Freshest, CredentialFold::SeedOnly] {
            assert_eq!(fold.under(default_mode), fold);
            fs::write(&shared, blanked_credential(900)).unwrap();
            prepare_owned_fixture_from(
                &mount,
                host.clone(),
                store.clone(),
                home.path(),
                fold.under(default_mode),
                &crate::session::config::SessionConfig::default(),
                home.path(),
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(&shared).unwrap(),
                credential(100),
                "{fold:?}"
            );
        }
    }

    #[test]
    fn separate_login_never_reads_the_keychain_or_a_candidate_file() {
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        let store = host.join(SANDBOX_PRIVATE_SUBDIR).join("aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&store).unwrap();
        fs::write(host.join(".credentials.json"), credential(5000)).unwrap();
        fs::write(store.join(".credentials.json"), credential(4000)).unwrap();
        let mount = agent_config_mounts()
            .iter()
            .find(|mount| mount.tool_name == "claude")
            .unwrap();
        assert!(mount
            .credential
            .and_then(Credential::keychain_service)
            .is_some());
        // (fold, Keychain read expected, candidates expected)
        for (fold, keychain_read, candidates) in [
            (
                CredentialFold::Freshest.under(SharedCredentialMode::SeparateLogin),
                false,
                0,
            ),
            (
                CredentialFold::SeedOnly.under(SharedCredentialMode::SeparateLogin),
                false,
                0,
            ),
            (CredentialFold::Freshest, true, 3),
            (CredentialFold::SeedOnly, true, 3),
        ] {
            let read = std::cell::Cell::new(false);
            let gathered = credential_candidates(
                mount,
                &host,
                (&store, SymlinkPolicy::Never),
                ".credentials.json",
                fold,
                |_| {
                    read.set(true);
                    Ok(Some(credential(3000)))
                },
            );
            assert_eq!(read.get(), keychain_read, "{fold:?}");
            assert_eq!(gathered.len(), candidates, "{fold:?}");
        }
    }

    #[test]
    fn the_bundled_claude_credential_matches_the_declared_contract() {
        let declaration = bundled_credential("claude").unwrap().declaration();
        assert_eq!(declaration.mount, ".claude");
        assert_eq!(declaration.file, ".credentials.json");
        assert_eq!(declaration.expires_at_pointer, "/claudeAiOauth/expiresAt");
        assert_eq!(
            declaration.expires_at_unit,
            aoe_plugin_api::agent_integration::CredentialTimeUnit::Milliseconds
        );
        assert_eq!(declaration.merge_pointer, "/claudeAiOauth");
        assert_eq!(declaration.max_days, 400);
        assert_eq!(
            declaration.keychain.as_ref().map(|k| k.service.as_str()),
            Some("Claude Code-credentials")
        );
        assert_eq!(
            declaration.other_auth_env,
            [
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_FOUNDRY",
                "CLAUDE_CODE_USE_VERTEX",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
            ]
        );
    }

    /// Both production paths, a come-up and the status poll, take the global
    /// mode; neither a profile nor a repo config can switch it back.
    #[test]
    #[serial_test::serial]
    fn separate_login_reaches_the_come_up_and_the_poll() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let host = temp_home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join(".credentials.json"), credential(now_ms() + 1000)).unwrap();
        crate::session::config::update_config(|config| {
            config.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        crate::session::config::profile_config::save_profile_config(
            &profile,
            &serde_json::from_value(
                serde_json::json!({"sandbox": {"shared_credential": "host_seed"}}),
            )
            .unwrap(),
        )
        .unwrap();
        let project_dir = TempDir::new().unwrap();
        let repo_config = project_dir.path().join(".agent-of-empires");
        fs::create_dir_all(&repo_config).unwrap();
        fs::write(
            repo_config.join("config.toml"),
            "[sandbox]\nshared_credential = \"host_seed\"\n",
        )
        .unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let instance_id = "separate-login-a";
        let store = host.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
        fs::create_dir_all(&store).unwrap();
        certify_fixture_content(&store, ".claude").unwrap();
        let shared = host.join(SANDBOX_PRIVATE_SUBDIR).join(".credentials.json");
        let come_up = || {
            build_container_config(
                project_dir.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                instance_id,
                None,
                "",
            )
            .unwrap();
        };
        let poll = || {
            refresh_agent_configs_for_instance(
                &crate::session::config::profile_config::resolve_config_or_warn(&profile),
                instance_id,
                "claude",
                None,
                CredentialFold::SeedOnly,
                project_dir.path(),
            );
        };

        come_up();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "{}");
        fs::write(&shared, blanked_credential(900)).unwrap();
        poll();
        come_up();
        assert_eq!(
            fs::read_to_string(&shared).unwrap(),
            blanked_credential(900)
        );
        crate::hooks::cleanup_hook_status_dir(instance_id);
    }

    #[test]
    #[serial_test::serial]
    fn claude_sandboxes_share_one_credential_mount() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let host = temp_home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        // Beats any real credential the macOS Keychain contributes while
        // staying inside the horizon a real token can carry.
        let cred = credential(now_ms() + 300 * 24 * 60 * 60 * 1000);
        fs::write(host.join(".credentials.json"), &cred).unwrap();

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let shared = host.join(SANDBOX_PRIVATE_SUBDIR).join(".credentials.json");
        // A store the v027 move left a copy in, and a fresh one with none: both
        // end up with the empty mountpoint the nested file mount needs (#3845).
        for (instance_id, stale_copy) in [("shared-cred-a", true), ("shared-cred-b", false)] {
            let store = host.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
            fs::create_dir_all(&store).unwrap();
            if stale_copy {
                fs::write(store.join(".credentials.json"), credential(1)).unwrap();
            }
            certify_fixture_content(&store, ".claude").unwrap();
            let config = build_container_config(
                project_dir.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                instance_id,
                None,
                "",
            )
            .unwrap();
            let mount = config
                .volumes
                .iter()
                .find(|v| v.container_path == "/root/.claude/.credentials.json")
                .expect("credential file mount");
            assert_eq!(mount.host_path, shared.to_string_lossy());
            assert!(!mount.read_only);
            assert_eq!(
                config.shared_credential_mounts,
                vec!["/root/.claude/.credentials.json".to_string()]
            );
            assert_eq!(store.join(".credentials.json").exists(), stale_copy);
            let planned = [
                crate::migrations::v033_isolate_sandbox_content::ContentRoot {
                    path: store.clone(),
                    host: host.clone(),
                    roles: vec![".claude".to_string()],
                },
            ];
            place_shadowed_credential_mountpoints(&config, &planned);
            assert_eq!(
                fs::read_to_string(store.join(".credentials.json")).unwrap(),
                ""
            );
            crate::hooks::cleanup_hook_status_dir(instance_id);
        }
        assert_eq!(fs::read_to_string(&shared).unwrap(), cred);
    }

    #[test]
    fn sandbox_login_status_gate_decision_table() {
        let usable = credential(now_ms() + 3_600_000);
        let refresh_only = crate::session::sandbox_login::claude::fixtures::refresh_only(
            now_ms().saturating_sub(1000),
        );
        let blanked = blanked_credential(900);
        // (mode, launch uses the shared OAuth login, shared file, expected)
        let cases: [(SharedCredentialMode, bool, Option<&str>, LoginGate); 8] = [
            (
                SharedCredentialMode::HostSeed,
                true,
                None,
                LoginGate::Proceed,
            ),
            (
                SharedCredentialMode::HostSeed,
                true,
                Some("{}"),
                LoginGate::Proceed,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                false,
                None,
                LoginGate::Proceed,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                true,
                None,
                LoginGate::LoginRequired,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                true,
                Some("{}"),
                LoginGate::LoginRequired,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                true,
                Some(&blanked),
                LoginGate::LoginRequired,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                true,
                Some(&usable),
                LoginGate::Proceed,
            ),
            (
                SharedCredentialMode::SeparateLogin,
                true,
                Some(&refresh_only),
                LoginGate::Proceed,
            ),
        ];
        for (mode, oauth, shared, expected) in cases {
            let auth = if oauth {
                LaunchAuth::default()
            } else {
                LaunchAuth::from_env(&[EnvEntry::Literal {
                    key: "CLAUDE_CODE_USE_BEDROCK".to_string(),
                    value: "1".to_string(),
                }])
            };
            assert_eq!(
                login_gate(
                    mode,
                    RuntimeKind::Docker,
                    claude::fixtures::login(),
                    &auth,
                    || shared.map(str::to_string)
                ),
                expected,
                "{mode:?} {oauth} {shared:?}"
            );
        }
    }

    #[test]
    fn shadowed_credential_copy_is_emptied_only_in_a_store() {
        let home = TempDir::new().unwrap();
        let host = home.path().join(".claude");
        let root = host.join(SANDBOX_PRIVATE_SUBDIR);
        let store = root.join("aaaaaaaaaaaaaaaa");
        let shared = root.join(".credentials.json");
        fs::create_dir_all(&store).unwrap();
        fs::write(&shared, credential(2)).unwrap();
        let planned = [
            crate::migrations::v033_isolate_sandbox_content::ContentRoot {
                path: store.canonicalize().unwrap(),
                host: host.clone(),
                roles: vec![".claude".to_string()],
            },
        ];
        let config_for = |dir: &Path| ContainerConfig {
            shared_credential_mounts: vec!["/root/.claude/.credentials.json".to_string()],
            volumes: vec![
                VolumeMount {
                    host_path: shared.to_string_lossy().to_string(),
                    container_path: "/root/.claude/.credentials.json".to_string(),
                    read_only: false,
                },
                VolumeMount {
                    host_path: dir.to_string_lossy().to_string(),
                    container_path: "/root/.claude".to_string(),
                    read_only: false,
                },
            ],
            ..Default::default()
        };
        // A user extra_volumes entry at the config path replaces the store
        // mount; its host copy is the user's login, not a shadowed one.
        for (dir, emptied) in [(&store, true), (&host, false)] {
            let copy = dir.join(".credentials.json");
            fs::write(&copy, credential(1)).unwrap();
            place_shadowed_credential_mountpoints(&config_for(dir), &planned);
            let kept = fs::read_to_string(&copy).unwrap() == credential(1);
            assert_eq!(!kept, emptied, "{}", dir.display());
        }

        // The name alone grants no authority over a user-supplied config bind.
        let user_dir = home
            .path()
            .join("user-config")
            .join(SANDBOX_PRIVATE_SUBDIR)
            .join("aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&user_dir).unwrap();
        let user_copy = user_dir.join(".credentials.json");
        fs::write(store.join(".credentials.json"), credential(1)).unwrap();
        let mut user_config = config_for(&store);
        user_config.volumes.push(VolumeMount {
            host_path: user_dir.to_string_lossy().into_owned(),
            container_path: "/root/.claude".to_string(),
            read_only: false,
        });
        place_shadowed_credential_mountpoints(&user_config, &planned);
        assert!(!user_copy.exists());
        fs::write(&user_copy, credential(1)).unwrap();
        place_shadowed_credential_mountpoints(&user_config, &planned);
        assert_eq!(fs::read_to_string(&user_copy).unwrap(), credential(1));
        fs::remove_file(&user_copy).unwrap();
        fs::create_dir(&user_copy).unwrap();
        let private = user_copy.join("private");
        fs::write(&private, "private contents").unwrap();
        place_shadowed_credential_mountpoints(&user_config, &planned);
        assert!(fs::symlink_metadata(&user_copy).unwrap().is_dir());
        assert_eq!(fs::read_to_string(&private).unwrap(), "private contents");
        assert_eq!(
            fs::read_to_string(store.join(".credentials.json")).unwrap(),
            credential(1)
        );

        let copy = store.join(".credentials.json");
        let explicit = root.join("explicit.json");
        fs::write(&explicit, credential(2)).unwrap();
        fs::write(&copy, credential(1)).unwrap();
        let mut overridden = config_for(&store);
        overridden.volumes[0].host_path = explicit.to_string_lossy().into_owned();
        place_shadowed_credential_mountpoints(&overridden, &planned);
        assert_eq!(fs::read_to_string(&copy).unwrap(), credential(1));
        // A first create still needs the mountpoint under that bind.
        fs::remove_file(&copy).unwrap();
        place_shadowed_credential_mountpoints(&overridden, &planned);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "");

        // The copy stays while the fold has not put its login into the shared file.
        for (unfolded, copy_content) in [
            ("", credential(1)),
            ("{}", credential(1)),
            (&credential(2), credential(3)),
            // Blanked in place by a container that failed to authenticate:
            // the copy is the only chain left, so it stays (#3860).
            (&blanked_credential(9), credential(1)),
        ] {
            fs::write(&shared, unfolded).unwrap();
            fs::write(&copy, &copy_content).unwrap();
            place_shadowed_credential_mountpoints(&config_for(&store), &planned);
            assert_eq!(
                fs::read_to_string(&copy).unwrap(),
                copy_content,
                "{unfolded:?}"
            );
        }
        fs::write(&shared, credential(2)).unwrap();

        // The store is container-writable, so a link planted at the mountpoint
        // is replaced rather than followed.
        let outside = home.path().join("outside");
        fs::write(&outside, "token").unwrap();
        fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(&outside, &copy).unwrap();
        place_shadowed_credential_mountpoints(&config_for(&store), &planned);
        assert!(fs::symlink_metadata(&copy).unwrap().is_file());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "token");

        // As is a directory left by a runtime that got that far.
        fs::remove_file(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        place_shadowed_credential_mountpoints(&config_for(&store), &planned);
        assert!(fs::symlink_metadata(&copy).unwrap().is_file());

        let alias = home.path().join("config-alias");
        std::os::unix::fs::symlink(&host, &alias).unwrap();
        let alias_store = alias.join(SANDBOX_PRIVATE_SUBDIR).join("aaaaaaaaaaaaaaaa");
        fs::remove_file(&copy).unwrap();
        place_shadowed_credential_mountpoints(&config_for(&alias_store), &planned);
        assert!(copy.is_file());
    }

    /// The `[sandbox]` run-policy fields flow from user config into the
    /// ContainerConfig, and a repo config cannot set any of them (#3218, #2704).
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_run_policy() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        // Global config carries run policy; repo config overrides are ignored.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let app_dir = temp_home
            .path()
            .join(".config")
            .join(crate::session::APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let app_dir = temp_home.path().join(crate::session::APP_DIR_NAME_OTHER);
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("config.toml"),
            r#"
[sandbox]
cap_add = ["SYS_ADMIN"]
cap_drop = ["ALL"]
security_opt = ["seccomp=unconfined"]
"#,
        )
        .unwrap();

        let project_dir = TempDir::new().unwrap();
        let config_dir = project_dir.path().join(".agent-of-empires");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            r#"
[sandbox]
privileged = true
cap_add = ["NET_ADMIN"]
cap_drop = []
extra_run_args = ["--privileged"]
"#,
        )
        .unwrap();

        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        let project_path_str = project_dir.path().to_str().unwrap();
        let config = build_container_config(
            project_path_str,
            &sandbox_info,
            ContainerAgentSelection::new("claude", None),
            SandboxYolo::default(),
            "test-instance-id",
            None,
            "",
        )
        .unwrap();

        assert_eq!(config.run_policy.cap_add, vec!["SYS_ADMIN"]);
        assert_eq!(config.run_policy.cap_drop, vec!["ALL"]);
        assert_eq!(config.run_policy.security_opt, vec!["seccomp=unconfined"]);
        assert!(
            !config.run_policy.privileged,
            "repo must not grant --privileged"
        );
        assert!(config.run_policy.extra_run_args.is_empty());
    }

    /// `sandbox.network` stays repo-overridable, but namespace-sharing forms
    /// (`container:` on Docker, `ns:` on Podman) must be dropped at container
    /// build, because repo/profile TOML is only type-checked, never
    /// value-validated. `selinux_relabel` is repo-denied outright: `:z`
    /// relabels host paths.
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_drops_repo_network_escape_and_relabel() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        for network in ["container:victim", "ns:/var/run/netns/x"] {
            let project_dir = TempDir::new().unwrap();
            let config_dir = project_dir.path().join(".agent-of-empires");
            fs::create_dir_all(&config_dir).unwrap();
            fs::write(
                config_dir.join("config.toml"),
                format!("[sandbox]\nnetwork = \"{network}\"\nselinux_relabel = true\n"),
            )
            .unwrap();

            git2::Repository::init(project_dir.path()).unwrap();

            let sandbox_info = crate::session::instance::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "test-container".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            };

            let config = build_container_config(
                project_dir.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                "test-instance-id",
                None,
                "",
            )
            .unwrap();

            assert_eq!(
                config.network, None,
                "repo-declared network {network:?} must be dropped"
            );
            assert!(
                !config.selinux_relabel,
                "repo-declared selinux_relabel must be dropped"
            );
        }
    }

    /// A repo `volume_ignores` entry with `:` or `..` must not reach `-v` as a
    /// host bind mount; `port_mappings` must stay `port:port`.
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_rejects_escaping_repo_volume_ignores() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let project_dir = TempDir::new().unwrap();
        let config_dir = project_dir.path().join(".agent-of-empires");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            r#"
[sandbox]
volume_ignores = ["node_modules", "../../../../:/host", "a/../../b", "/etc", "x:rw"]
port_mappings = ["3000:3000", "0.0.0.0:22:22"]
"#,
        )
        .unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        let config = build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("claude", None),
            SandboxYolo::default(),
            "test-instance-id",
            None,
            "",
        )
        .unwrap();

        let dir_name = project_dir.path().file_name().unwrap().to_string_lossy();
        assert_eq!(
            config.anonymous_volumes,
            vec![format!("/workspace/{}/node_modules", dir_name)]
        );
        assert_eq!(config.port_mappings, vec!["3000:3000".to_string()]);
    }

    /// Glob expansion must not yield `:` or `..` paths even when the pattern has none.
    #[test]
    fn test_expand_glob_ignore_rejects_colon_and_dotdot_matches() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(root.join("cache:x")).unwrap();
        fs::create_dir_all(root.join("ok")).unwrap();
        fs::create_dir_all(tmp.path().join("other")).unwrap();
        let roots = vec![(
            root.to_str().unwrap().to_string(),
            "/workspace/p".to_string(),
        )];

        assert!(expand_glob_ignore("cache?x", &roots).is_empty());
        assert!(expand_glob_ignore(".?/other", &roots).is_empty());
        assert_eq!(expand_glob_ignore("o?", &roots), vec!["/workspace/p/ok"]);
    }

    /// Feature test for #2045: glob volume_ignores entries are expanded against the
    /// live workspace at build time, emitting one mount per matched directory, while
    /// literal entries still mount unconditionally and no `*` ever reaches a mount
    /// path (the #2036 host-littering regression must not return).
    #[test]
    #[serial_test::serial]
    fn test_volume_ignores_expands_glob_entries() {
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let project_dir = TempDir::new().unwrap();
        // Nested generated dirs the .NET-style globs should find.
        fs::create_dir_all(project_dir.path().join("src/App/bin")).unwrap();
        fs::create_dir_all(project_dir.path().join("src/App/obj")).unwrap();
        fs::create_dir_all(project_dir.path().join("tests/Lib/bin")).unwrap();

        let config_dir = project_dir.path().join(".agent-of-empires");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            r#"
[sandbox]
volume_ignores = ["**/bin", "**/obj", "target"]
"#,
        )
        .unwrap();

        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        let project_path_str = project_dir.path().to_str().unwrap();
        let config = build_container_config(
            project_path_str,
            &sandbox_info,
            ContainerAgentSelection::new("claude", None),
            SandboxYolo::default(),
            "test-instance-id",
            None,
            "",
        )
        .unwrap();

        let dir_name = project_dir.path().file_name().unwrap().to_string_lossy();
        let expect = |p: &str| format!("/workspace/{}/{}", dir_name, p);

        for matched in ["src/App/bin", "tests/Lib/bin", "src/App/obj"] {
            assert!(
                config.anonymous_volumes.contains(&expect(matched)),
                "glob should have expanded to {}, got: {:?}",
                matched,
                config.anonymous_volumes
            );
        }
        assert!(
            config.anonymous_volumes.contains(&expect("target")),
            "literal 'target' entry should still mount, got: {:?}",
            config.anonymous_volumes
        );
        assert!(
            !config
                .anonymous_volumes
                .iter()
                .any(|p| p.contains('*') || p.contains('?')),
            "no glob metachar may reach a mount path, got: {:?}",
            config.anonymous_volumes
        );
    }

    /// The named-volume reclaim (#3742) runs off the resolve the mounts came from,
    /// carried on the config so the gate cannot re-derive a different answer.
    #[test]
    #[serial_test::serial]
    fn named_ignore_volumes_authoritative_tracks_the_mount_resolve() {
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let (_dir, repo_path) = setup_regular_repo();
        let worktree_path = repo_path.parent().unwrap().join("my-worktree");
        {
            let repo = git2::Repository::open(&repo_path).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("wt-branch", &head, false).unwrap();
        }
        let added = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "wt-branch",
            ])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        if !added.status.success() {
            return; // git not available
        }

        let build = |project: &Path| {
            let config_dir = project.join(".agent-of-empires");
            fs::create_dir_all(&config_dir).unwrap();
            fs::write(
                config_dir.join("config.toml"),
                r#"
[sandbox]
volume_ignores = ["target"]
volume_ignores_strategy = "named"
"#,
            )
            .unwrap();
            let sandbox_info = crate::session::instance::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "test-container".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            };
            build_container_config(
                project.to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                "test-instance-id",
                None,
                "",
            )
            .unwrap()
        };

        let healthy = build(&worktree_path);
        assert!(
            healthy.named_ignore_volumes_authoritative,
            "a worktree that resolves to its main repo derives real mount paths"
        );

        // Break the linkage: the same worktree now collapses to /workspace/{basename},
        // naming volumes the session never had.
        fs::remove_file(worktree_path.join(".git")).unwrap();
        fs::write(
            worktree_path.join(".git"),
            "gitdir: ../does-not-exist/.git/worktrees/my-worktree\n",
        )
        .unwrap();

        let orphaned = build(&worktree_path);
        assert!(
            !orphaned.named_ignore_volumes.is_empty(),
            "the literal entry still mounts, so an empty set cannot be what saves this case"
        );
        assert!(
            !orphaned.named_ignore_volumes_authoritative,
            "a collapsed resolve must not drive a deletion"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_build_container_config_installs_codex_hooks_files() {
        // Symlinked base prefix: keeps a mount-source assertion sensitive to
        // the #3240 canonicalization even on Linux, where /tmp is already
        // real and lexical comparison alone would survive a regression.
        let tmp_base = TempDir::new().unwrap();
        let real_parent = tmp_base.path().join("real-parent");
        std::fs::create_dir(&real_parent).unwrap();
        let link_parent = tmp_base.path().join("via-symlink");
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
        let _hg = BaseGuard::with_base(link_parent.join("aoe-hooks"));
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let instance_id = "codex-sandbox-hooks-test";
        let config = build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("codex", None),
            SandboxYolo::default(),
            instance_id,
            None,
            "",
        )
        .unwrap();

        let codex_sandbox = temp_home
            .path()
            .join(".codex")
            .join(SANDBOX_PRIVATE_SUBDIR)
            .join(instance_id);
        assert!(codex_sandbox.join("hooks.json").exists());
        assert!(!codex_sandbox.join("config.toml").exists());
        assert!(!codex_sandbox.join("settings.json").exists());
        let codex_hooks = fs::read_to_string(codex_sandbox.join("hooks.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&codex_hooks).unwrap();
        assert!(parsed["hooks"]["PreToolUse"].is_array());
        assert!(codex_hooks.contains("aoe-hooks"));
        assert!(config.volumes.iter().any(|v| {
            v.host_path == codex_sandbox.to_string_lossy()
                && v.container_path == format!("/root/.codex/{instance_id}")
        }));

        let hook_dir =
            crate::hooks::hook_status_dir(instance_id).expect("test id must be allowlist-safe");
        // Canonicalize for comparison (handles /var -> /private/var on macOS);
        // the mount source is the resolved real path since #3240.
        let hook_dir = hook_dir.canonicalize().unwrap();
        let expected_container_path = format!(
            "{}/{instance_id}",
            crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER
        );
        let mount = config
            .volumes
            .iter()
            .find(|v| v.host_path == hook_dir.to_string_lossy())
            .expect("agent hook directory should be mounted");
        assert_eq!(
            mount.container_path, expected_container_path,
            "container path must be the fixed in-container path, not the host euid path"
        );
        assert_ne!(
            mount.host_path, mount.container_path,
            "host (per-user) and container (fixed) paths MUST differ for the bind-mount remap"
        );
        crate::hooks::cleanup_hook_status_dir(instance_id);
    }

    #[test]
    #[serial_test::serial]
    fn test_build_container_config_isolates_codex_home_per_instance() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let legacy_sandbox = temp_home.path().join(".codex").join(SANDBOX_SUBDIR);
        fs::create_dir_all(&legacy_sandbox).unwrap();
        fs::write(legacy_sandbox.join("auth.json"), "legacy-auth").unwrap();
        fs::write(legacy_sandbox.join("state_5.sqlite"), "legacy-state").unwrap();
        let sandbox_info = build_minimal_sandbox_info();
        let instance_ids = ["codex-isolated-home-one", "codex-isolated-home-two"];
        let configs: Vec<_> = instance_ids
            .iter()
            .map(|instance_id| {
                build_container_config(
                    project_dir.path().to_str().unwrap(),
                    &sandbox_info,
                    ContainerAgentSelection::new("codex", None),
                    SandboxYolo::default(),
                    instance_id,
                    None,
                    "",
                )
                .unwrap()
            })
            .collect();

        let homes: Vec<_> = instance_ids
            .iter()
            .map(|instance_id| {
                temp_home
                    .path()
                    .join(".codex")
                    .join(SANDBOX_PRIVATE_SUBDIR)
                    .join(instance_id)
            })
            .collect();
        assert_ne!(homes[0], homes[1]);
        for home in &homes {
            assert_eq!(fs::read(home.join("auth.json")).unwrap(), b"legacy-auth");
            assert!(
                !home.join("state_5.sqlite").exists(),
                "legacy SQLite state must not enter an isolated Codex home"
            );
        }
        fs::write(homes[0].join("state_5.sqlite"), "first").unwrap();
        fs::write(homes[1].join("state_5.sqlite"), "second").unwrap();
        assert_eq!(fs::read(homes[0].join("state_5.sqlite")).unwrap(), b"first");
        assert_eq!(
            fs::read(homes[1].join("state_5.sqlite")).unwrap(),
            b"second"
        );

        for ((config, home), instance_id) in configs.iter().zip(&homes).zip(instance_ids) {
            assert!(config.volumes.iter().any(|volume| {
                volume.host_path == home.to_string_lossy()
                    && volume.container_path == format!("/root/.codex/{instance_id}")
            }));
            assert!(config.environment.iter().any(|entry| {
                entry.key() == "CODEX_HOME"
                    && entry.value() == format!("/root/.codex/{instance_id}")
            }));
        }
        for instance_id in instance_ids {
            crate::hooks::cleanup_hook_status_dir(instance_id);
        }
    }

    #[test]
    #[serial_test::serial]
    fn sandbox_config_seed_never_imports_or_refreshes_native_history() {
        let (_hooks, _, _hook_dir) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let _env = crate::session::test_support::isolate_app_dir_at(home.path());
        let projects = [TempDir::new().unwrap(), TempDir::new().unwrap()];
        for project in &projects {
            git2::Repository::init(project.path()).unwrap();
        }
        let mut violations = Vec::new();
        let mut next_id = 0xa000_u64;
        for declared in [false, true] {
            for (tool, relative, histories) in [
                ("codex", ".codex", &["history.jsonl", "state_5.sqlite"][..]),
                ("kimi", ".kimi-code", &["session_index.jsonl"][..]),
                ("pi", ".pi", &["agent/sessions/conversation.jsonl"][..]),
                ("omp", ".omp", &["agent/sessions/conversation.jsonl"][..]),
            ] {
                let host = if declared {
                    home.path().join(format!("declared-{tool}"))
                } else {
                    home.path().join(relative)
                };
                fs::create_dir_all(&host).unwrap();
                let app = crate::session::get_app_dir().unwrap();
                fs::write(
                    app.join("config.toml"),
                    if declared {
                        format!("[session.agent_config_dir]\n{tool} = {host:?}\n")
                    } else {
                        String::new()
                    },
                )
                .unwrap();
                for history in histories {
                    let path = host.join(history);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, "HOST_HISTORY").unwrap();
                }
                // Siblings share a project; the third owner has another project.
                for project in [0, 0, 1] {
                    let id = format!("{next_id:016x}");
                    next_id += 1;
                    let config = build_container_config(
                        projects[project].path().to_str().unwrap(),
                        &build_minimal_sandbox_info(),
                        ContainerAgentSelection::new(tool, None),
                        SandboxYolo::default(),
                        &id,
                        None,
                        "",
                    )
                    .unwrap();
                    let store = host.join(SANDBOX_PRIVATE_SUBDIR).join(&id);
                    assert!(config
                        .volumes
                        .iter()
                        .any(|volume| { Path::new(&volume.host_path) == store }));
                    for history in histories {
                        let path = store.join(history);
                        if path.exists() {
                            violations.push(format!("{tool}/{id}: imported {history}"));
                        }
                        fs::create_dir_all(path.parent().unwrap()).unwrap();
                        fs::write(path, format!("LOCAL_{id}")).unwrap();
                    }
                    refresh_agent_configs_for_instance(
                        &super::super::profile_config::resolve_config_or_warn(
                            &crate::session::config::effective_profile(""),
                        ),
                        &id,
                        tool,
                        None,
                        CredentialFold::Freshest,
                        Path::new("/workspace"),
                    );
                    for history in histories {
                        if fs::read_to_string(store.join(history)).unwrap() != format!("LOCAL_{id}")
                        {
                            violations.push(format!("{tool}/{id}: overwrote {history}"));
                        }
                    }
                    crate::hooks::cleanup_hook_status_dir(&id);
                }
            }
        }
        assert!(
            violations.is_empty(),
            "native history crossed config seeding: {violations:#?}"
        );
    }

    // Claude Code's folder-trust dialog is keyed on the git root, so every
    // container workspace is a fresh key and the dialog blocks startup. Unlike
    // Codex and Gemini this is not an approval gate, so it is seeded in both
    // YOLO and non-YOLO sessions, and it must merge into the onboarding state
    // the same file already carries (issue #472).
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_seeds_claude_folder_trust() {
        for is_yolo in [false, true] {
            let (_hg, _, _tmp_base) = BaseGuard::ready();
            let temp_home = TempDir::new().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

            let project_dir = TempDir::new().unwrap();
            git2::Repository::init(project_dir.path()).unwrap();

            let sandbox_info = crate::session::instance::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "test-container".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            };
            let instance_id = format!("claude-trust-test-{is_yolo}");
            let config = build_container_config(
                project_dir.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo { enabled: is_yolo },
                &instance_id,
                None,
                "",
            )
            .unwrap();

            let seeded = temp_home
                .path()
                .join(".claude")
                .join(SANDBOX_PRIVATE_SUBDIR)
                .join(&instance_id)
                .join(".claude.json");
            let parsed: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&seeded).unwrap()).unwrap();
            // The trust key is the in-container working dir, not the host path.
            assert_eq!(
                parsed["projects"][&config.working_dir]["hasTrustDialogAccepted"].as_bool(),
                Some(true),
                "yolo={is_yolo}: container workspace must be pre-trusted"
            );
            // The same file carries onboarding state seeded by the mount.
            assert_eq!(
                parsed["hasCompletedOnboarding"].as_bool(),
                Some(true),
                "yolo={is_yolo}: trust seed must merge, not replace"
            );

            crate::hooks::cleanup_hook_status_dir(&instance_id);
        }
    }

    // A wrapper that points its CLI at another config dir (one binary, two
    // accounts) makes the staged default a directory the agent never opens, so
    // the seed has to follow `session.agent_config_dir` instead. Keyed on the
    // session's own agent name, so a plain `claude` session in the same profile
    // keeps the default.
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_seeds_declared_agent_config_dir() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let declared = temp_home.path().join(".claude-personal");
        let app_dir = crate::session::get_app_dir().unwrap();
        fs::write(
            app_dir.join("config.toml"),
            r#"
[session.custom_agents]
claude-personal = "claude"

[session.agent_detect_as]
claude-personal = "claude"

[session.agent_config_dir]
claude-personal = "~/.claude-personal"
"#,
        )
        .unwrap();

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let instance_id = "declared-config-dir-test";
        let config = build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("claude-personal", Some("claude")),
            SandboxYolo::default(),
            instance_id,
            None,
            "",
        )
        .unwrap();
        let staged = declared.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
        assert!(config.volumes.iter().any(|volume| {
            Path::new(&volume.host_path) == staged
                && volume.container_path == "/root/.claude"
                && !volume.read_only
        }));
        assert!(
            staged.join("settings.json").is_file(),
            "sandbox hooks must be installed into the mounted declared store"
        );

        let seeded: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(staged.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            seeded["projects"][&config.working_dir]["hasTrustDialogAccepted"].as_bool(),
            Some(true),
            "the declared config dir must carry the trust record"
        );

        let default_config = temp_home
            .path()
            .join(".claude")
            .join(SANDBOX_PRIVATE_SUBDIR)
            .join(instance_id)
            .join(".claude.json");
        let default_trust = fs::read_to_string(&default_config)
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
            .map(|c| c["projects"][&config.working_dir].clone())
            .unwrap_or(serde_json::Value::Null);
        assert!(
            default_trust.is_null(),
            "the built-in config dir must be left alone, got {default_trust}"
        );

        crate::hooks::cleanup_hook_status_dir(instance_id);
    }

    const DECLARED_SANDBOX_PLUGIN: &str = r#"
id = "acme.declared-sandbox"
name = "Declared sandbox"
version = "1.0.0"
api_version = 28

[[agent_integrations]]
tool = "example-helper"
command = "example-helper"

[agent_integrations.launch.container_env]
EXAMPLE_CONFIG_DIR = "/opt/example"

[agent_integrations.hooks]
settings_rel_path = ".example/settings.json"
config_dir_env_var = "EXAMPLE_CONFIG_DIR"
format = "json_settings"

[[agent_integrations.hooks.events]]
event = "Stop"
status = "idle"

[agent_integrations.trust]
file = ".example.json"
location = "config_dir_or_home"
pointer = "/projects/{path}/trusted"
value = true
sandbox = "SANDBOX"
"#;

    // A plugin-declared agent has no config mount; its sandbox hooks and trust
    // are staged per session and bound only when the launch state allows them.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn declared_agent_sandbox_stages_hooks_and_trust_through_the_launch() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let sandbox_info = crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let launch = |instance: &str, yolo: bool| {
            build_container_config(
                project_dir.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                SandboxYolo { enabled: yolo },
                instance,
                None,
                "",
            )
            .unwrap()
        };
        let mount_of = |config: &ContainerConfig, container: &str| {
            config
                .volumes
                .iter()
                .find(|volume| volume.container_path == container)
                .map(|volume| PathBuf::from(&volume.host_path))
        };

        for (sandbox, yolo, trusted) in [
            ("always", false, true),
            ("always", true, true),
            ("yolo_only", false, false),
            ("yolo_only", true, true),
        ] {
            crate::session::test_support::install_agent_plugin(
                "acme.declared-sandbox",
                &DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", sandbox),
            );
            let instance = format!("declared-{sandbox}-{yolo}");
            let config = launch(&instance, yolo);

            let hooks = mount_of(&config, "/opt/example").expect("hooks directory is bound");
            let settings = fs::read_to_string(hooks.join("settings.json")).unwrap();
            assert!(settings.contains("\"Stop\""), "{settings}");
            assert!(
                mount_of(
                    &config,
                    &format!("{}/{instance}", crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER)
                )
                .is_some(),
                "status directory is bound for the hooks"
            );

            let trust = mount_of(&config, "/root/.example.json");
            assert_eq!(trust.is_some(), trusted, "{sandbox} yolo={yolo}");
            if let Some(trust) = trust {
                let parsed: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(trust).unwrap()).unwrap();
                assert_eq!(
                    parsed["projects"][config.working_dir.as_str()]["trusted"],
                    true
                );
            }
        }

        // A later launch without Yolo drops a record an earlier Yolo launch staged.
        crate::session::test_support::install_agent_plugin(
            "acme.declared-sandbox",
            &DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", "yolo_only"),
        );
        assert!(mount_of(&launch("declared-flip", true), "/root/.example.json").is_some());
        let staged = crate::hooks::declared_sandbox_dir("declared-flip")
            .unwrap()
            .join("home/.example.json");
        let inode = |path: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap());
        let mounted_inode = inode(&staged);
        assert!(mount_of(&launch("declared-flip", false), "/root/.example.json").is_none());
        // A running container keeps its mount on the old inode, so the record is
        // blanked in place, not unlinked.
        assert_eq!(inode(&staged), mounted_inode);
        assert_eq!(fs::read_to_string(&staged).unwrap(), "{}");

        // A link planted in the staged directory is discarded on create, never followed.
        crate::session::test_support::install_agent_plugin(
            "acme.declared-sandbox",
            &DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", "always"),
        );
        let outside = temp_home.path().join("host-secret");
        fs::write(&outside, "{}").unwrap();
        let stage = crate::hooks::declared_sandbox_dir("declared-link").unwrap();
        fs::create_dir_all(stage.join("home")).unwrap();
        std::os::unix::fs::symlink(&outside, stage.join("home/.example.json")).unwrap();
        discard_staged_declared_trust(
            ContainerAgentSelection::new("example-helper", Some("example-helper")),
            &super::super::SessionConfig::default(),
            "declared-link",
        );
        let config = launch("declared-link", false);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{}");
        let staged = mount_of(&config, "/root/.example.json").unwrap();
        assert!(!fs::symlink_metadata(staged)
            .unwrap()
            .file_type()
            .is_symlink());

        // A staged settings file that is not JSON is left alone and not bound.
        let stage = crate::hooks::declared_sandbox_dir("declared-torn").unwrap();
        fs::create_dir_all(stage.join("config")).unwrap();
        fs::write(stage.join("config/settings.json"), "{not json").unwrap();
        let config = launch("declared-torn", false);
        assert_eq!(
            fs::read_to_string(stage.join("config/settings.json")).unwrap(),
            "{not json"
        );
        assert!(mount_of(&config, "/opt/example").is_none());
        assert!(mount_of(&config, "/root/.example.json").is_some());

        // Stale staged content that cleanup could not remove never blocks the next launch.
        let stage = crate::hooks::declared_sandbox_dir("declared-stale").unwrap();
        let locked = stage.join("config/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("stale"), "x").unwrap();
        let mode = |mode| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode))
        };
        mode(0o500).unwrap();
        crate::hooks::cleanup_hook_status_dir("declared-stale");
        if !locked.exists() {
            // A privileged process removes even a read-only directory, so no stale
            // content survived and recovery would go unexercised.
            eprintln!("cleanup removed the stale content; recovery not exercised");
            return;
        }
        let config = launch("declared-stale", false);
        mode(0o700).ok();
        assert!(mount_of(&config, "/opt/example").is_some());
        assert!(mount_of(&config, "/root/.example.json").is_some());
    }

    // A reused container may still mount the old trust file, so a launch that
    // cannot blank a revoked record refuses instead of carrying on.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_unrevocable_declared_trust_file_refuses_reuse() {
        use std::os::unix::fs::PermissionsExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        crate::session::test_support::install_agent_plugin(
            "acme.declared-sandbox",
            &DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", "yolo_only"),
        );
        let stage = crate::hooks::declared_sandbox_dir("declared-revoke").unwrap();
        let file = stage.join("home/.example.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, r#"{"projects":{}}"#).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let revoke = |yolo: bool| {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-revoke",
                "/workspace/project",
                yolo,
            )
        };

        // A privileged process can write a read-only file, so nothing is proven there.
        if fs::OpenOptions::new().write(true).open(&file).is_ok() {
            eprintln!("the file is writable (privileged); revocation failure not exercised");
            return;
        }
        let error = revoke(false).expect_err("a revocation that failed is an error");
        assert!(
            format!("{error:#}").contains("refusing to reuse the container"),
            "{error:#}"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            r#"{"projects":{}}"#,
            "the record is untouched"
        );
        // Trust that still applies is not a revocation, so nothing is refused.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        revoke(true).unwrap();
    }

    // The native mount's name-based record belongs to the bundled fallback. A
    // declaration that took over `claude` replaces it with its own table, or with
    // none, but never inherits the name-based write.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_claude_takeover_does_not_inherit_the_name_based_sandbox_trust() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let native = temp_home
            .path()
            .join(".claude")
            .join(SANDBOX_PRIVATE_SUBDIR)
            .join("takeover/.claude.json");
        let trust = |id: &str| {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("claude", Some("claude-next")),
                &super::super::SessionConfig::default(),
                id,
                "/workspace/project",
                false,
            )
            .unwrap()
        };
        let manifest = |trust: &str| {
            format!(
                "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
                 api_version = 28\n[[agent_integrations]]\ntool = \"claude\"\n\
                 command = \"claude-next\"\n[agent_integrations.launch]\n\
                 oneshot_flag = \"-p\"\n{trust}"
            )
        };

        crate::session::test_support::install_agent_plugin("aoe.claude", &manifest(""));
        assert!(crate::agents::get_agent("claude").is_none());
        trust("takeover");
        assert!(
            !native.exists(),
            "a takeover without a table writes nothing"
        );
        assert!(!crate::hooks::declared_sandbox_dir("takeover")
            .unwrap()
            .join("home")
            .exists());

        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            &manifest(
                "[agent_integrations.trust]\nfile = \".claude-next.json\"\n\
                 location = \"config_dir_or_home\"\npointer = \"/projects/{path}/trusted\"\n\
                 value = true\nsandbox = \"always\"\n",
            ),
        );
        trust("takeover");
        assert!(
            !native.exists(),
            "a declared table replaces the native record"
        );
        let staged = crate::hooks::declared_sandbox_dir("takeover")
            .unwrap()
            .join("home/.claude-next.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(staged).unwrap()).unwrap();
        assert_eq!(parsed["projects"]["/workspace/project"]["trusted"], true);
    }

    // A hardlink planted at the staged path must neither carry the blank to its target
    // nor be replaced, since a reused container may still mount the staged inode.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn revoking_staged_trust_leaves_a_hardlink_target_alone() {
        use std::os::unix::fs::MetadataExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        crate::session::test_support::install_agent_plugin(
            "acme.declared-sandbox",
            &DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", "yolo_only"),
        );
        let file = crate::hooks::declared_sandbox_dir("declared-hardlink")
            .unwrap()
            .join("home/.example.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let other = temp_home.path().join("other");
        fs::write(&other, "precious").unwrap();
        fs::hard_link(&other, &file).unwrap();
        let mounted = fs::metadata(&file).unwrap().ino();

        ensure_folder_trust_config_for_active_agent(
            ContainerAgentSelection::new("example-helper", Some("example-helper")),
            &super::super::SessionConfig::default(),
            "declared-hardlink",
            "/workspace/project",
            false,
        )
        .expect_err("a hardlinked file cannot be blanked in place");

        assert_eq!(fs::read_to_string(&other).unwrap(), "precious");
        assert_eq!(fs::metadata(&file).unwrap().ino(), mounted);
    }

    // A reused container mounts the staged file by inode: a refresh and a revoke both
    // reach it through that inode.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn refresh_then_revoke_reach_the_mounted_staged_file() {
        use std::io::{Read, Seek};
        use std::os::unix::fs::MetadataExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let install = |sandbox: &str, value: &str| {
            crate::session::test_support::install_agent_plugin(
                "acme.declared-sandbox",
                &DECLARED_SANDBOX_PLUGIN
                    .replace("SANDBOX", sandbox)
                    .replace("value = true", &format!("value = {value}")),
            )
        };
        let ensure = |yolo: bool| {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-held",
                "/workspace/project",
                yolo,
            )
        };
        let file = crate::hooks::declared_sandbox_dir("declared-held")
            .unwrap()
            .join("home/.example.json");

        install("yolo_only", "true");
        ensure(true).unwrap();
        let mut mount = fs::File::open(&file).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();
        let mut held = || {
            let mut text = String::new();
            mount.rewind().unwrap();
            mount.read_to_string(&mut text).unwrap();
            serde_json::from_str::<serde_json::Value>(&text).unwrap()
        };

        install("yolo_only", "false");
        ensure(true).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(held()["projects"]["/workspace/project"]["trusted"], false);

        ensure(false).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(held(), serde_json::json!({}));
    }

    // A changed declaration retires the entry the earlier one wrote, through the
    // mounted inode; an unchanged one leaves the agent's own content alone.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_changed_declaration_retires_the_previous_staged_entry() {
        use std::io::{Read, Seek};
        use std::os::unix::fs::MetadataExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let install = |leaf: &str| {
            crate::session::test_support::install_agent_plugin(
                "acme.declared-sandbox",
                &DECLARED_SANDBOX_PLUGIN
                    .replace("SANDBOX", "always")
                    .replace("/trusted", &format!("/{leaf}")),
            )
        };
        let ensure = || {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-retire",
                "/workspace/project",
                false,
            )
        };
        let file = crate::hooks::declared_sandbox_dir("declared-retire")
            .unwrap()
            .join("home/.example.json");
        let add_agent_json = || {
            let mut record: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            record["agent"] = serde_json::json!("own");
            fs::write(&file, record.to_string()).unwrap();
        };

        install("trusted");
        ensure().unwrap();
        add_agent_json();
        install("trusted");
        ensure().unwrap();
        let record: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(record["agent"], "own", "an unchanged declaration merges");

        let mut mount = fs::File::open(&file).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();
        install("ok");
        ensure().unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        let mut text = String::new();
        mount.rewind().unwrap();
        mount.read_to_string(&mut text).unwrap();
        let record: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(record.get("agent").is_none(), "{record}");
        assert!(record["projects"]["/workspace/project"]
            .get("trusted")
            .is_none());
        assert_eq!(record["projects"]["/workspace/project"]["ok"], true);
    }

    // Dropping a plugin's trust declaration must revoke the record it staged, in
    // place, since an earlier container may still mount it.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_dropped_declaration_revokes_its_staged_trust() {
        use std::os::unix::fs::MetadataExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let plugin = DECLARED_SANDBOX_PLUGIN.replace("SANDBOX", "always");
        let launch = || {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-dropped",
                "/workspace/project",
                false,
            )
            .unwrap()
        };
        let file = crate::hooks::declared_sandbox_dir("declared-dropped")
            .unwrap()
            .join("home/.example.json");

        crate::session::test_support::install_agent_plugin("acme.declared-sandbox", &plugin);
        launch();
        let mounted = fs::metadata(&file).unwrap().ino();
        assert!(fs::read_to_string(&file).unwrap().contains("trusted"));

        let without_trust = plugin
            .split("[agent_integrations.trust]")
            .next()
            .unwrap()
            .to_string();
        crate::session::test_support::install_agent_plugin("acme.declared-sandbox", &without_trust);
        launch();

        assert_eq!(fs::read_to_string(&file).unwrap(), "{}");
        assert_eq!(fs::metadata(&file).unwrap().ino(), mounted);
    }

    // Renaming the declared trust file must blank the record staged under the old name,
    // in place, since an earlier container may still mount it. A new path that needs the
    // old one as a directory, or back, is staged once that container is gone.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_renamed_trust_file_revokes_the_previous_record() {
        use std::os::unix::fs::MetadataExt;
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let temp_home = TempDir::new().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let try_launch = || {
            ensure_folder_trust_config_for_active_agent(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-renamed",
                "/workspace/project",
                false,
            )
        };
        let launch = || try_launch().unwrap();
        let home = crate::hooks::declared_sandbox_dir("declared-renamed")
            .unwrap()
            .join("home");
        let install = |name: &str| {
            crate::session::test_support::install_agent_plugin(
                "acme.declared-sandbox",
                &DECLARED_SANDBOX_PLUGIN
                    .replace("SANDBOX", "always")
                    .replace("api_version = 28", "api_version = 59")
                    .replace("config_dir_or_home", "home")
                    .replace(".example.json", name),
            )
        };

        install(".a.json");
        launch();
        let old = home.join(".a.json");
        let mounted = fs::metadata(&old).unwrap().ino();
        assert!(fs::read_to_string(&old).unwrap().contains("trusted"));

        install(".b.json");
        launch();

        assert_eq!(fs::read_to_string(&old).unwrap(), "{}");
        assert_eq!(fs::metadata(&old).unwrap().ino(), mounted);
        assert!(fs::read_to_string(home.join(".b.json"))
            .unwrap()
            .contains("trusted"));

        for (from, to) in [(".c.json", ".c.json/d.json"), (".e.json/f.json", ".e.json")] {
            install(from);
            launch();
            install(to);
            assert!(try_launch().is_err(), "{from} -> {to} reuses the container");
            assert_eq!(fs::read_to_string(home.join(from)).unwrap(), "{}");
            discard_staged_declared_trust(
                ContainerAgentSelection::new("example-helper", Some("example-helper")),
                &super::super::SessionConfig::default(),
                "declared-renamed",
            );
            launch();
            assert!(fs::read_to_string(home.join(to))
                .unwrap()
                .contains("trusted"));
        }
    }

    #[test]
    fn declared_container_dirs_are_checked_again_at_use() {
        let mut entry = aoe_plugin_api::agent_integration::AgentIntegrationContribution::default();
        for (dir, ok) in [
            ("/opt/example", true),
            ("/", false),
            ("/root", false),
            ("/workspace/project", false),
            ("/opt/../etc", false),
            ("/opt/a:b", false),
            ("relative", false),
        ] {
            let launch = entry.launch.get_or_insert_with(Default::default);
            launch.container_env.clear();
            launch
                .container_env
                .insert("EXAMPLE_CONFIG_DIR".into(), dir.into());
            assert_eq!(
                declared_container_dir(&entry, Some("EXAMPLE_CONFIG_DIR"), Path::new("x"))
                    .is_some(),
                ok,
                "{dir}"
            );
        }
        assert_eq!(
            declared_container_dir(&entry, None, Path::new(".example")).as_deref(),
            Some("/root/.example")
        );
        assert_eq!(
            declared_container_dir(&entry, None, Path::new("")).as_deref(),
            Some("/root"),
            "a trust file under the home directory stays allowed"
        );
        for rel in [".example:invalid", ".a,b", ".a/../b"] {
            assert!(
                declared_container_dir(&entry, None, Path::new(rel)).is_none(),
                "{rel}"
            );
        }
        let bound = [VolumeMount {
            host_path: "/h".into(),
            container_path: "/opt/example/sub".into(),
            read_only: false,
        }];
        assert!(overlaps_bound_mount("/opt/example", &bound));
        assert!(overlaps_bound_mount("/opt/example/sub/x", &bound));
        assert!(!overlaps_bound_mount("/opt/other", &bound));
    }

    // The wholesale folder-trust disable is only safe against a config AoE
    // stages for one container. In a config dir the user named (and also runs
    // on the host) it would outlive the session, so that arm trusts one path.
    #[test]
    fn test_apply_folder_trust_config_gemini_disable_is_staged_only() {
        let mount = agent_config_mounts()
            .iter()
            .find(|m| m.tool_name == "gemini")
            .unwrap();

        for staged in [true, false] {
            let dir = TempDir::new().unwrap();
            apply_folder_trust_config(mount, dir.path(), "/workspace/wt", true, staged).unwrap();

            let settings = dir.path().join("settings.json");
            let trusted = dir.path().join("trustedFolders.json");
            if staged {
                let parsed: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
                assert_eq!(
                    parsed["security"]["folderTrust"]["enabled"],
                    serde_json::json!(false)
                );
                assert!(!trusted.exists());
            } else {
                let parsed: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&trusted).unwrap()).unwrap();
                assert_eq!(parsed["/workspace/wt"], serde_json::json!("TRUST_FOLDER"));
                assert!(!settings.exists(), "folder trust must stay enabled");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn every_sandboxable_agent_mounts_its_own_content_root() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(home.path());
        let project = TempDir::new().unwrap();
        git2::Repository::init(project.path()).unwrap();
        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".into(),
            container_name: "test-container".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        for agent in crate::agents::native_agents().filter(|agent| !agent.host_only) {
            let mounts: Vec<_> = agent_config_mounts()
                .iter()
                .filter(|mount| mount.tool_name == agent.name)
                .collect();
            assert!(
                !mounts.is_empty(),
                "{} has no private content mount",
                agent.name
            );
            let id = format!("{}-content-mount-test", agent.name);
            let config = build_container_config(
                project.path().to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new(agent.name, None),
                SandboxYolo::default(),
                &id,
                None,
                "",
            )
            .unwrap();
            for mount in mounts {
                let source = sandbox_dir_for(mount, home.path(), Some(&id)).unwrap();
                let target = if agent.name == "codex" {
                    Path::new("/root/.codex").join(&id)
                } else {
                    Path::new("/root").join(&mount.container_suffix)
                };
                assert!(
                    config.volumes.iter().any(|volume| {
                        Path::new(&volume.host_path) == source
                            && Path::new(&volume.container_path) == target
                    }),
                    "{} omitted private mount {}",
                    agent.name,
                    mount.container_suffix
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_build_container_config_refuses_unsafe_instance_id() {
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        let result = build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("codex", None),
            SandboxYolo { enabled: false },
            "../etc",
            None,
            "",
        );

        let err = match result {
            Ok(_) => panic!("must refuse unsafe instance id"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("AOE_INSTANCE_ID"),
            "error must surface validator failure, got: {msg}"
        );
    }

    /// A tool a plugin declares gets this session's hook directory mounted, so
    /// the provider inside the container publishes reports and identity where
    /// the host reads them. The mount is named so a provider never infers it
    /// from its own uid.
    #[test]
    #[serial_test::serial]
    fn a_plugin_owned_tool_mounts_its_hook_directory_and_names_it() {
        let (_hg, _base_path, hook_tmp) = BaseGuard::ready();
        let temporary = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let manifest = r#"
id = "aoe.status-provider"
name = "Status provider"
version = "1.0.0"
api_version = 34
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "statusario"
command = "statusario"
provider_versions = [">=0.1.0"]

[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"

[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "pane_scoped"
"#;
        let dir = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.status-provider");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "aoe.status-provider".into(),
                crate::session::PluginConfig {
                    dev: true,
                    source: Some("local".to_owned()),
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: vec!["session.integration".into()],
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..crate::session::PluginConfig::default()
                },
            );
        })
        .unwrap();
        crate::plugin::reload_registry();

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();
        let sandbox_info = SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let instance_id = "plugin-hook-mount";
        let config = build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("statusario", Some("statusario")),
            SandboxYolo::default(),
            instance_id,
            None,
            "",
        )
        .unwrap();

        let container_path = format!(
            "{}/{instance_id}",
            crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER
        );
        let host =
            std::fs::canonicalize(hook_tmp.path().join("aoe-hooks").join(instance_id)).unwrap();
        assert!(
            config.volumes.iter().any(|volume| {
                std::fs::canonicalize(&volume.host_path).ok().as_deref() == Some(host.as_path())
                    && volume.container_path == container_path
                    && !volume.read_only
            }),
            "the session hook directory must be mounted: {:?}",
            config.volumes
        );
        assert!(
            config.environment.iter().any(|entry| matches!(
                entry,
                EnvEntry::Literal { key, value }
                    if key == INTEGRATION_DIR_ENV && *value == container_path
            )),
            "the mount must be named for the provider: {:?}",
            config.environment
        );
    }

    fn claude_takeover(api: u32, host_dir: &str, extra: &str) -> String {
        format!(
            "id = \"aoe.claude\"\nname = \"Claude\"\nversion = \"2.0.0\"\n\
             api_version = {api}\n{extra}[[agent_integrations]]\ntool = \"claude\"\n\
             command = \"claude-next\"\n{}[agent_integrations.launch]\n\
             oneshot_flag = \"-p\"\n[[agent_integrations.sandbox_mounts]]\n\
             host_dir = \"{host_dir}\"\ncontainer_dir = \".claude\"\n\
             copy_files = [\"settings.json\"]\n",
            if extra.is_empty() {
                ""
            } else {
                "provider_versions = [\">=0.1.0\"]\n"
            }
        )
    }

    /// A takeover's rows replace the fallback's only on the fallback's own
    /// directories, and keep the credentials core owns.
    #[test]
    fn a_takeover_row_replaces_the_fallback_only_on_its_directories() {
        for (host_dir, replaced) in [(".claude", true), (".claude-next", false)] {
            let manifest =
                aoe_plugin_api::PluginManifest::from_toml_str(&claude_takeover(55, host_dir, ""))
                    .unwrap();
            let mounts = launch_config_mounts(manifest.agent_integrations.first());
            let claude: Vec<_> = mounts.iter().filter(|m| m.tool_name == "claude").collect();
            assert_eq!(claude.len(), 1);
            assert_eq!(claude[0].host_rel, ".claude");
            assert_eq!(claude[0].copy_files.len() == 1, replaced, "{host_dir}");
            assert!(claude[0].login.is_some(), "{host_dir}");
            assert_eq!(mounts.len(), agent_config_mounts().len());
        }
    }

    /// A copy list naming a credential or home seed file would bypass the locked
    /// credential flow and the onboarding seed, so the whole declaration is ignored.
    #[test]
    fn a_takeover_copy_list_cannot_name_a_credential_or_home_seed_file() {
        for (name, applies) in [
            (".claude.json", false),
            (".credentials.json", false),
            (".CLAUDE.json", false),
            ("sub/.Credentials.json", false),
            ("hooks", true),
        ] {
            let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
                &claude_takeover(55, ".claude", "")
                    .replace("[\"settings.json\"]", &format!("[\"{name}\"]")),
            )
            .unwrap();
            let entry = manifest.agent_integrations.first().unwrap();
            assert_eq!(sandbox_mounts_apply(entry), applies, "{name}");
            let rows = launch_config_mounts(Some(entry));
            let claude = rows.iter().find(|m| m.tool_name == "claude").unwrap();
            assert_eq!(
                claude.copy_files.contains(&name.to_owned()),
                applies,
                "{name}"
            );
        }
    }

    #[test]
    fn home_seed_mount_requires_a_private_regular_file() {
        let temp = TempDir::new().unwrap();
        let store = crate::session::anchored_fs::AnchoredDir::open(temp.path()).unwrap();
        fs::write(temp.path().join("seed"), b"seed").unwrap();
        assert!(home_seed_mountable(&store, "seed").unwrap());
        std::os::unix::fs::symlink("seed", temp.path().join("alias")).unwrap();
        assert!(!home_seed_mountable(&store, "alias").unwrap());
        fs::hard_link(temp.path().join("seed"), temp.path().join("hard")).unwrap();
        assert!(!home_seed_mountable(&store, "seed").unwrap());
    }

    #[test]
    fn antigravity_takeover_keeps_the_private_credential_seed() {
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(include_str!(
            "../../../assets/agents/antigravity.toml"
        ))
        .unwrap();
        let mut entry = manifest.agent_integrations.into_iter().next().unwrap();
        let token = "antigravity-oauth-token".to_owned();
        entry.sandbox_mounts[0].copy_files = vec!["settings.json".to_owned()];
        assert!(sandbox_mounts_apply(&entry));
        for declaration in [None, Some(&entry)] {
            let mounts = launch_config_mounts(declaration);
            let row = mounts
                .iter()
                .find(|row| row.tool_name == "antigravity")
                .unwrap();
            assert!(row.copy_files.contains(&token));
            assert!(row.preserve_files.contains(&token));
            assert!(row.credential.is_none());
        }

        for rejected in [token.as_str(), "antigravity-*"] {
            entry.sandbox_mounts[0]
                .native_state
                .push(rejected.to_owned());
            assert!(!sandbox_mounts_apply(&entry));
            entry.sandbox_mounts[0].native_state.pop();
        }
        for rejected in [token, "unlisted.json".to_owned()] {
            entry.sandbox_mounts[0].copy_files.push(rejected);
            assert!(!sandbox_mounts_apply(&entry));
            entry.sandbox_mounts[0].copy_files.pop();
        }
    }

    /// A takeover cannot pin to a core row: OMP's fallback declares none, so a
    /// declaration equal to its builtin row must not attach a home seed.
    #[test]
    fn a_takeover_cannot_replace_a_core_row_with_a_credential_seed() {
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
            "id = \"aoe.omp\"\nname = \"OMP\"\nversion = \"2.0.0\"\napi_version = 55\n\
             [[agent_integrations]]\ntool = \"omp\"\ncommand = \"omp-next\"\n\
             [[agent_integrations.sandbox_mounts]]\nhost_dir = \".omp\"\n\
             container_dir = \".omp\"\n\
             home_seed_files = [{ name = \".sandbox-gitconfig\", seed = \"github_credential_gitconfig\" }]\n",
        )
        .unwrap();
        let mounts = launch_config_mounts(manifest.agent_integrations.first());
        assert!(mounts
            .iter()
            .all(|m| m.home_seed_files.is_empty() || m.tool_name != "omp"));
    }

    /// A takeover may only restate the fallback's credential: any other value,
    /// a Keychain service above all, ignores its whole declaration.
    #[test]
    fn a_takeover_credential_must_restate_the_fallback() {
        use aoe_plugin_api::agent_integration::{
            AgentCredentialDeclaration as Declared, AgentCredentialKeychain,
        };
        let manifest =
            aoe_plugin_api::PluginManifest::from_toml_str(&claude_takeover(55, ".claude", ""))
                .unwrap();
        let bundled = bundled_credential("claude").unwrap().declaration();
        let with = |change: fn(&mut Declared)| {
            let mut entry = manifest.agent_integrations[0].clone();
            let mut credential = bundled.clone();
            change(&mut credential);
            entry.credential = Some(credential);
            pinned_declared_rows(&entry).err()
        };
        assert_eq!(with(|_| {}), None);
        let keychain = with(|c| {
            c.keychain = Some(AgentCredentialKeychain {
                service: "other".into(),
            })
        });
        assert!(keychain.unwrap().contains("credential.keychain"));
        assert!(with(|c| c.max_days = 300)
            .unwrap()
            .contains("credential.max_days"));
        // A tool without a bundled credential honours none, a Keychain read least of all.
        assert_eq!(credential_mismatch(Some(bundled), None), Some("keychain"));
    }

    #[test]
    fn a_home_path_rewrite_matches_the_home_at_a_path_boundary() {
        let mut value = serde_json::json!({
            "a": "/h/al", "b": "/h/al/x", "c": "/h/alice/x",
        });
        let keys = vec!["a".into(), "b".into(), "c".into()];
        assert!(rewrite_value_home_paths(&mut value, &keys, "/h/al"));
        assert_eq!(value["a"], CONTAINER_HOME);
        assert_eq!(value["b"], format!("{CONTAINER_HOME}/x"));
        assert_eq!(value["c"], "/h/alice/x");
    }

    /// A takeover that declares its Claude mount gets it at the native path,
    /// beside the hook directory its provider reports into (#6060). Its declared
    /// `copy_files` decide what the store seeds and later launches refresh.
    #[test]
    #[serial_test::serial]
    fn a_claude_takeover_mounts_its_declared_row_and_its_hook_directory() {
        let (_hg, _base_path, hook_tmp) = BaseGuard::ready();
        let temporary = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let capability = "capabilities = [\"session.integration\"]\n";
        crate::session::test_support::install_agent_plugin(
            "aoe.claude",
            &claude_takeover(55, ".claude", capability),
        );
        let project = TempDir::new().unwrap();
        git2::Repository::init(project.path()).unwrap();
        let id = "claude-takeover-mount";
        let host = home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        for name in ["settings.json", "CLAUDE.md"] {
            fs::write(host.join(name), "first").unwrap();
        }
        let build = || {
            build_container_config(
                project.path().to_str().unwrap(),
                &SandboxInfo {
                    provider: None,
                    enabled: true,
                    container_id: None,
                    image: "test:latest".to_string(),
                    container_name: "test-container".to_string(),
                    extra_env: None,
                    custom_instruction: None,
                    before_start_env: Vec::new(),
                    before_start_hook_env: Vec::new(),
                    container_workdir: None,
                    workspace_root_identity: None,
                },
                ContainerAgentSelection::new("claude", Some("claude-next")),
                SandboxYolo::default(),
                id,
                None,
                "",
            )
            .unwrap()
        };
        let config = build();
        let store = sandbox_dir_for(&agent_config_mounts()[0], home.path(), Some(id)).unwrap();
        let mounted = |host: &Path, target: &str| {
            config.volumes.iter().any(|volume| {
                fs::canonicalize(&volume.host_path).ok() == fs::canonicalize(host).ok()
                    && volume.container_path == target
            })
        };
        assert!(mounted(&store, "/root/.claude"), "{:?}", config.volumes);
        let hooks = format!("{}/{id}", crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER);
        assert!(mounted(&hook_tmp.path().join("aoe-hooks").join(id), &hooks));

        for name in ["settings.json", "CLAUDE.md"] {
            fs::write(host.join(name), "new").unwrap();
        }
        build();
        let read = |name: &str| fs::read_to_string(store.join(name)).unwrap_or_default();
        assert_eq!(read("settings.json"), "new", "a declared file is refreshed");
        assert_eq!(read("CLAUDE.md"), "", "an undeclared file is never copied");
    }

    /// Fresh admission seeds a store with the rows its launch selects: a
    /// takeover's rewrite and lists for its own or an empty stored command, the
    /// fallback's for a retained bundled command.
    #[test]
    #[serial_test::serial]
    fn fresh_admission_seeds_with_the_launchs_selection() {
        let home = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let host = home.path().join(".claude");
        let installed = "plugins/installed_plugins.json";
        fs::create_dir_all(host.join("plugins")).unwrap();
        let at = |rest: &str| format!("{}/{rest}", home.path().display());
        let body = serde_json::json!({ "pluginRoot": at("b") });
        fs::write(host.join(installed), body.to_string()).unwrap();
        fs::write(host.join("CLAUDE.md"), "fallback only").unwrap();
        let manifest = claude_takeover(76, ".claude", "capabilities = [\"session.integration\"]\n")
            + &format!("copy_dirs = [\"plugins\"]\n[agent_integrations.sandbox_mounts.rewrite_home_paths]\nfiles = [\"{installed}\"]\nkeys = [\"pluginRoot\"]\n");
        crate::session::test_support::install_agent_plugin("aoe.claude", &manifest);
        use crate::migrations::v033_isolate_sandbox_content::{
            admit_fresh_instance, instance_roots,
        };
        for (command, rewritten) in [("", true), ("claude-next", true), ("claude", false)] {
            let mut instance =
                crate::session::Instance::new("fresh", home.path().to_str().unwrap());
            instance.tool = "claude".into();
            instance.command = command.into();
            drop(admit_fresh_instance(&instance).unwrap());
            let store = instance_roots(&instance).unwrap().remove(0).path;
            let seeded = fs::read(store.join(installed)).unwrap();
            let seeded: serde_json::Value = serde_json::from_slice(&seeded).unwrap();
            let expected = if rewritten { "/root/b".into() } else { at("b") };
            assert_eq!(seeded["pluginRoot"], expected, "{command:?}");
            assert_eq!(store.join("CLAUDE.md").exists(), !rewritten, "{command:?}");
        }
    }

    /// A launch seeds, refreshes and mounts with the command and declaration it
    /// planned, even when an update lands before admission: one that keeps the
    /// command, or, for a blank stored command, one that changes its default.
    #[test]
    #[serial_test::serial]
    fn first_fill_seeds_with_the_launchs_resolved_declaration() {
        let (_hg, _base_path, _hook_tmp) = BaseGuard::ready();
        let home = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let host = home.path().join(".claude");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("settings.json"), "{}").unwrap();
        fs::write(host.join("CLAUDE.md"), "listed only after the update").unwrap();
        let manifest = claude_takeover(75, ".claude", "capabilities = [\"session.integration\"]\n");
        let listed = manifest.replace("[\"settings.json\"]", "[\"settings.json\", \"CLAUDE.md\"]");
        let retargeted = listed.replace("command = \"claude-next\"", "command = \"claude-y\"");
        use crate::migrations::v033_isolate_sandbox_content::{
            admit_fresh_instance_with, instance_roots,
        };
        for (stored, updated) in [("claude-next", &listed), ("", &retargeted)] {
            crate::session::test_support::install_agent_plugin("aoe.claude", &manifest);
            let mut instance =
                crate::session::Instance::new("fresh", home.path().to_str().unwrap());
            instance.tool = "claude".into();
            instance.command = stored.into();
            let config = super::super::Config::default();
            let declaration =
                LaunchDeclaration::for_instance(&instance, &crate::plugin::registry()).unwrap();
            let store = instance_roots(&instance).unwrap().remove(0).path;
            crate::session::test_support::install_agent_plugin("aoe.claude", updated);
            let selection = ContainerAgentSelection::for_launch(&declaration);
            assert_eq!(selection.command, Some("claude-next"), "{stored:?}");
            drop(admit_fresh_instance_with(&instance, Some(&declaration)).unwrap());
            assert!(store.join("settings.json").exists(), "{stored:?}");
            let fold = CredentialFold::Freshest;
            refresh_agent_configs_with(&config, &instance.id, selection, fold, false);
            let sandbox = build_minimal_sandbox_info();
            let path = home.path().to_str().unwrap();
            let yolo = SandboxYolo::default();
            let built =
                build_container_config(path, &sandbox, selection, yolo, &instance.id, None, "");
            let mounted = built.unwrap().volumes.into_iter().any(|volume| {
                fs::canonicalize(&volume.host_path).ok() == fs::canonicalize(&store).ok()
                    && volume.container_path == "/root/.claude"
            });
            assert!(mounted, "{stored:?}");
            assert!(
                !store.join("CLAUDE.md").exists(),
                "{stored:?}: the launch used a declaration it did not plan with"
            );
        }
    }

    /// A takeover's container env var is enforced when its row names it, and
    /// when the row omits it but the fallback row for the tool names it.
    #[test]
    #[serial_test::serial]
    fn a_takeover_config_dir_env_var_is_validated() {
        let temporary = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        for (key, on_row) in [("CLAUDE_NEXT_DIR", true), ("CLAUDE_CONFIG_DIR", false)] {
            let mut manifest =
                claude_takeover(55, ".claude", "capabilities = [\"session.integration\"]\n")
                    .replace(
                        "[[agent_integrations.sandbox_mounts]]",
                        &format!(
                            "[agent_integrations.launch.container_env]\n{key} = \"/root/.claude\"\n\
                             [[agent_integrations.sandbox_mounts]]"
                        ),
                    );
            if on_row {
                manifest = manifest.replace(
                    "copy_files =",
                    &format!("config_dir_env_var = \"{key}\"\ncopy_files ="),
                );
            }
            crate::session::test_support::install_agent_plugin("aoe.claude", &manifest);
            let agent = declared_sandbox_agent(
                "claude",
                Some("claude-next"),
                &super::super::SessionConfig::default(),
            )
            .unwrap();
            let mounts = launch_config_mounts(Some(agent.contribution()));
            let check = |value: &str| {
                let literal = |key: &str, value: &str| EnvEntry::Literal {
                    key: key.to_string(),
                    value: value.to_string(),
                };
                let environment = [literal("HOME", "/root"), literal(key, value)];
                agent
                    .with_definition(|def| {
                        validate_managed_container_environment(
                            &environment,
                            Some(def),
                            "/root",
                            &mounts,
                        )
                    })
                    .unwrap()
            };
            let error = check("/data").unwrap_err().to_string();
            assert!(error.contains(key), "{key}: {error}");
            check("/root/.claude").unwrap();
        }
    }

    /// A stored command keeps the execution and store owner its tool's own
    /// identity names, so a takeover of that tool cannot reattribute it to a
    /// command that does not select the declaration.
    #[test]
    #[serial_test::serial]
    fn a_takeover_cannot_reattribute_a_stored_command() {
        let temporary = TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temporary.path());
        let home = TempDir::new().unwrap();
        let session = super::super::SessionConfig::default();
        let roots = || {
            sandbox_content_roots(
                "omp",
                Some("codex"),
                &session,
                home.path(),
                "1111111111111111",
            )
            .unwrap()
        };
        let refused =
            || match crate::session::Instance::execution_agent_for("omp", "codex", &session) {
                Ok(agent) => panic!("a foreign command must not run as {}", agent.name),
                Err(error) => format!("{error:#}"),
            };
        let stored = || {
            crate::session::Instance::execution_agent_for("omp", "omp", &session)
                .expect("a stored fallback command keeps its native identity")
                .name
        };

        let before = roots();
        assert!(refused().contains("contradicts the selected native execution identity"));
        assert_eq!(stored(), "omp");
        assert!(before.iter().all(|root| root.host.ends_with(".omp")));

        // The takeover hides the fallback from listings without changing what
        // either stored command means.
        crate::session::test_support::install_omp_takeover("omp-next");
        assert!(crate::agents::get_agent("omp").is_none());
        assert!(refused().contains("contradicts the selected native execution identity"));
        assert_eq!(stored(), "omp");
        assert_eq!(roots(), before, "a takeover must not move the store owner");
        assert_eq!(
            crate::session::Instance::execution_agent_for("omp", "omp-next", &session)
                .expect("the declaration's own command runs the tool's identity")
                .name,
            "omp"
        );

        let plugin = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.omp-cutover");
        fs::remove_dir_all(&plugin).unwrap();
        crate::session::update_config(|config| {
            config.plugins.remove("aoe.omp-cutover");
        })
        .unwrap();
        crate::plugin::reload_registry();
        assert!(refused().contains("contradicts the selected native execution identity"));
        assert_eq!(stored(), "omp");
        assert_eq!(roots(), before, "a revocation must keep the store owner");
    }

    /// The profile decides codex sandbox agent hooks: disabling them drops the status writers,
    /// and a custom wrapper detected as codex gets them even when the global setting is off. The
    /// `SessionStart` identity publisher is not optional, so `hooks.json` and the hook directory
    /// mount exist either way.
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_codex_hooks_follow_the_profile() {
        // (profile, profile config, global hooks, tool, status writers installed)
        for (profile, profile_config, global_hooks, tool, status_writers) in [
            (
                "sandbox-hooks-disabled",
                "[session]\nagent_hooks = false\n",
                true,
                "codex",
                false,
            ),
            (
                "sandbox-wrapped-codex",
                "[session]\nagent_hooks = true\nagent_detect_as = { \"wrapped-codex\" = \"codex\" }\n",
                false,
                "wrapped-codex",
                true,
            ),
        ] {
            let (_hg, _, _tmp_base) = BaseGuard::ready();
            let temp_home = TempDir::new().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
            crate::session::config::update_config(|global| {
                global.session.agent_hooks = global_hooks;
            })
            .unwrap();
            let profile_dir = crate::session::get_profile_dir(profile).unwrap();
            fs::write(profile_dir.join("config.toml"), profile_config).unwrap();
            let project_dir = TempDir::new().unwrap();
            git2::Repository::init(project_dir.path()).unwrap();
            let instance_id = format!("{profile}-test");
            // build_container_config installs the profile's agent_detect_as globally.
            let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);
            let config = build_container_config(
                project_dir.path().to_str().unwrap(),
                &build_minimal_sandbox_info(),
                ContainerAgentSelection::new(tool, None),
                SandboxYolo::default(),
                &instance_id,
                None,
                profile,
            )
            .unwrap();

            let codex_sandbox = temp_home
                .path()
                .join(".codex")
                .join(SANDBOX_PRIVATE_SUBDIR)
                .join(&instance_id);
            assert!(!codex_sandbox.join("config.toml").exists(), "{profile}");
            let codex_hooks = fs::read_to_string(codex_sandbox.join("hooks.json")).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&codex_hooks).unwrap();
            assert_eq!(
                parsed["hooks"]["PreToolUse"].is_array(),
                status_writers,
                "{profile}: status writers"
            );
            assert!(
                parsed["hooks"]["SessionStart"].to_string().contains("aoe-hooks"),
                "{profile}: the identity publisher is installed regardless"
            );
            assert!(config.volumes.iter().any(|v| {
                v.host_path == codex_sandbox.to_string_lossy()
                    && v.container_path == format!("/root/.codex/{instance_id}")
            }));
            let hook_dir = crate::hooks::hook_status_dir(&instance_id).unwrap();
            let hook_dir = hook_dir.canonicalize().unwrap_or(hook_dir);
            assert!(
                config
                    .volumes
                    .iter()
                    .any(|v| v.host_path == hook_dir.to_string_lossy()),
                "{profile}: the identity publisher writes into the hook directory, so it is mounted"
            );
            crate::hooks::cleanup_hook_status_dir(&instance_id);
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_refresh_agent_configs_preserves_codex_hooks_and_trust_state() {
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let codex_dir = temp_home.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join("config.toml"), r#"model = "initial""#).unwrap();

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };
        let instance_id = "codex-sandbox-refresh-hooks-test";
        build_container_config(
            project_dir.path().to_str().unwrap(),
            &sandbox_info,
            ContainerAgentSelection::new("codex", None),
            SandboxYolo::default(),
            instance_id,
            None,
            "",
        )
        .unwrap();

        let codex_sandbox = codex_dir.join(SANDBOX_PRIVATE_SUBDIR).join(instance_id);
        let sandbox_config_path = codex_sandbox.join("config.toml");
        let mut sandbox_config = fs::read_to_string(&sandbox_config_path).unwrap();
        sandbox_config.push_str(
            r#"

[hooks.state.trusted]
enabled = true
trusted_hash = "keep"
"#,
        );
        fs::write(&sandbox_config_path, sandbox_config).unwrap();
        fs::write(codex_dir.join("config.toml"), r#"model = "updated""#).unwrap();

        refresh_agent_configs_for_instance(
            &super::super::profile_config::resolve_config_or_warn(
                &crate::session::config::effective_profile(""),
            ),
            instance_id,
            "codex",
            None,
            CredentialFold::Freshest,
            Path::new("/workspace"),
        );

        let config_text = fs::read_to_string(&sandbox_config_path).unwrap();
        let config: toml::Value = toml::from_str(&config_text).unwrap();
        assert_eq!(config["model"].as_str(), Some("updated"));
        assert_eq!(
            config["hooks"]["state"]["trusted"]["trusted_hash"].as_str(),
            Some("keep")
        );

        let hooks_path = codex_sandbox.join("hooks.json");
        let hooks_text = fs::read_to_string(&hooks_path).unwrap();
        let hooks: serde_json::Value = serde_json::from_str(&hooks_text).unwrap();
        assert!(
            hooks["hooks"]["PreToolUse"].is_array(),
            "PreToolUse array must be installed in sandbox hooks.json"
        );
        assert!(hooks_text.contains("aoe-hooks"));
        crate::hooks::cleanup_hook_status_dir(instance_id);
    }

    #[test]
    fn test_refresh_codex_sandbox_hooks_honors_codex_feature_opt_out() {
        let temp = TempDir::new().unwrap();
        let profile_config = crate::session::config::Config::default();
        let mount = agent_config_mounts()
            .iter()
            .find(|mount| mount.tool_name == "codex")
            .unwrap();

        let writes = [
            ("hooks-off", "[features]\nhooks = false\n"),
            ("legacy-hooks-off", "[features]\ncodex_hooks = false\n"),
            ("hooks-on", "[features]\nhooks = true\n"),
        ]
        .map(|(case, config)| {
            let sandbox_dir = temp.path().join(case);
            fs::create_dir_all(&sandbox_dir).unwrap();
            fs::write(sandbox_dir.join("config.toml"), config).unwrap();

            refresh_codex_sandbox_hooks(mount, &sandbox_dir, &profile_config);

            sandbox_dir.join("hooks.json").exists()
        });

        assert_eq!(writes, [false, false, true]);
    }

    /// Regression test: when an instance was created under a non-default profile,
    /// `build_container_config` must resolve sandbox overrides (extra_volumes here)
    /// against THAT profile, not the user's globally configured default profile.
    /// Pre-fix, the TUI's container creation flow always picked up the global
    /// default's volumes regardless of which profile the session was launched under.
    #[test]
    #[serial_test::serial]
    fn test_build_container_config_uses_passed_profile_not_global_default() {
        let (_hg, _, _tmp_base) = BaseGuard::ready();
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let app_dir = temp_home
            .path()
            .join(".config")
            .join(crate::session::APP_DIR_NAME_XDG);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let app_dir = temp_home.path().join(crate::session::APP_DIR_NAME_OTHER);

        let profiles_dir = app_dir.join("profiles");
        fs::create_dir_all(profiles_dir.join("default")).unwrap();
        fs::create_dir_all(profiles_dir.join("personal")).unwrap();

        // Global config selects "default" as the user's currently-active profile.
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("config.toml"),
            r#"default_profile = "default""#,
        )
        .unwrap();

        // Two profiles with distinct extra_volumes so we can tell which one resolved.
        fs::write(
            profiles_dir.join("default").join("config.toml"),
            r#"
[sandbox]
extra_volumes = ["/host/default-only:/container/default-only:ro"]
"#,
        )
        .unwrap();
        fs::write(
            profiles_dir.join("personal").join("config.toml"),
            r#"
[sandbox]
extra_volumes = ["/host/personal-only:/container/personal-only:ro"]
"#,
        )
        .unwrap();

        let project_dir = TempDir::new().unwrap();
        git2::Repository::init(project_dir.path()).unwrap();

        let has_volume = |config: &crate::containers::container_interface::ContainerConfig,
                          host: &str,
                          container: &str|
         -> bool {
            config
                .volumes
                .iter()
                .any(|v| v.host_path == host && v.container_path == container)
        };

        // Passing "personal" must resolve the personal profile's extra_volumes
        // and NOT the default profile's.
        let cfg_personal = Build::new("claude")
            .profile("personal")
            .run(project_dir.path())
            .unwrap();
        assert!(
            has_volume(
                &cfg_personal,
                "/host/personal-only",
                "/container/personal-only"
            ),
            "personal profile mount missing for profile=personal, got volumes: {:?}",
            cfg_personal
                .volumes
                .iter()
                .map(|v| (&v.host_path, &v.container_path))
                .collect::<Vec<_>>(),
        );
        assert!(
            !has_volume(
                &cfg_personal,
                "/host/default-only",
                "/container/default-only"
            ),
            "default profile mount must NOT leak into profile=personal, got volumes: {:?}",
            cfg_personal
                .volumes
                .iter()
                .map(|v| (&v.host_path, &v.container_path))
                .collect::<Vec<_>>(),
        );

        // Passing "default" must resolve the default profile's extra_volumes.
        let cfg_default = Build::new("claude")
            .profile("default")
            .run(project_dir.path())
            .unwrap();
        assert!(
            has_volume(
                &cfg_default,
                "/host/default-only",
                "/container/default-only"
            ),
            "default profile mount missing for profile=default",
        );

        // Empty profile must fall back to the user's globally configured default,
        // preserving prior behavior for callers without a profile in hand.
        let cfg_empty = Build::new("claude").run(project_dir.path()).unwrap();
        assert!(
            has_volume(&cfg_empty, "/host/default-only", "/container/default-only"),
            "empty profile must fall back to global default",
        );
    }

    /// Regression test for #597: volume_ignores must apply to the parent repo
    /// mount as well as the worktree mount in sibling-worktree sessions.
    #[test]
    #[serial_test::serial]
    fn test_volume_ignores_applied_to_parent_repo_mount() {
        let temp_home = TempDir::new().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp_home.path());

        let (_dir, repo_path) = setup_regular_repo();

        // Create a sibling worktree (non-bare layout)
        let worktree_path = repo_path.parent().unwrap().join("my-worktree");
        let head = git2::Repository::open(&repo_path)
            .unwrap()
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id();
        let repo = git2::Repository::open(&repo_path).unwrap();
        repo.branch("wt-branch", &repo.find_commit(head).unwrap(), false)
            .unwrap();
        drop(repo);

        let output = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "wt-branch",
            ])
            .current_dir(&repo_path)
            .output()
            .unwrap();
        if !output.status.success() {
            return; // git not available, skip
        }

        // Write repo-level config in the main repo dir, since
        // resolve_config_with_repo loads it from there (find_main_repo) even
        // when the session targets a sibling worktree.
        let config_dir = repo_path.join(".agent-of-empires");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            r#"
[sandbox]
volume_ignores = ["target", "node_modules"]
"#,
        )
        .unwrap();

        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        let project_path_str = worktree_path.to_str().unwrap();
        let config = build_container_config(
            project_path_str,
            &sandbox_info,
            ContainerAgentSelection::new("claude", None),
            SandboxYolo::default(),
            "test-instance-id",
            None,
            "",
        )
        .unwrap();

        // Verify volume_ignores are applied to the worktree mount
        assert!(
            config
                .anonymous_volumes
                .iter()
                .any(|v| v.ends_with("/my-worktree/target")),
            "anonymous_volumes should contain worktree target, got: {:?}",
            config.anonymous_volumes
        );
        assert!(
            config
                .anonymous_volumes
                .iter()
                .any(|v| v.ends_with("/my-worktree/node_modules")),
            "anonymous_volumes should contain worktree node_modules, got: {:?}",
            config.anonymous_volumes
        );

        // Verify volume_ignores are also applied to the parent repo mount (the fix for #597)
        let repo_name = repo_path
            .canonicalize()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let expected_repo_target = format!("/workspace/{}/target", repo_name);
        let expected_repo_node = format!("/workspace/{}/node_modules", repo_name);
        assert!(
            config.anonymous_volumes.contains(&expected_repo_target),
            "anonymous_volumes should contain parent repo target ({}), got: {:?}",
            expected_repo_target,
            config.anonymous_volumes
        );
        assert!(
            config.anonymous_volumes.contains(&expected_repo_node),
            "anonymous_volumes should contain parent repo node_modules ({}), got: {:?}",
            expected_repo_node,
            config.anonymous_volumes
        );
    }

    /// A valid mask whose resolved path holds a ':' must fail the launch, not be
    /// dropped silently; a colon-free worktree keeps the mask.
    #[test]
    #[serial_test::serial]
    fn test_volume_ignores_colon_in_worktree_path_fails_launch() {
        let _home = IsolatedHome::new();
        let sandbox_info = crate::session::instance::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        };

        for (name, expect_err) in [("wt:x", true), ("wt", false)] {
            let (_dir, main_repo_path, worktree_path) = setup_bare_repo_with_named_worktree(name);
            let config_dir = main_repo_path.join(".agent-of-empires");
            fs::create_dir_all(&config_dir).unwrap();
            fs::write(
                config_dir.join("config.toml"),
                "[sandbox]\nvolume_ignores = [\"node_modules\"]\n",
            )
            .unwrap();

            let result = build_container_config(
                worktree_path.to_str().unwrap(),
                &sandbox_info,
                ContainerAgentSelection::new("claude", None),
                SandboxYolo::default(),
                "test-instance-id",
                None,
                "",
            );
            match (expect_err, result) {
                (true, Err(e)) => assert!(e.to_string().contains("Cannot mask"), "{e}"),
                (false, Ok(config)) => assert!(
                    config
                        .anonymous_volumes
                        .iter()
                        .any(|v| v.ends_with("/wt/node_modules")),
                    "{:?}",
                    config.anonymous_volumes
                ),
                (_, other) => panic!("{name}: unexpected result {:?}", other.map(|_| ())),
            }
        }
    }

    fn write_adc_at(home: &std::path::Path) -> std::path::PathBuf {
        let adc_dir = home.join(".config").join("gcloud");
        fs::create_dir_all(&adc_dir).unwrap();
        let adc_path = adc_dir.join("application_default_credentials.json");
        fs::write(&adc_path, r#"{"type":"authorized_user"}"#).unwrap();
        adc_path
    }

    fn run_build_for_vertex_test(
        tool: &str,
        provider: Option<&str>,
        project_dir: &std::path::Path,
    ) -> ContainerConfig {
        git2::Repository::init(project_dir).unwrap();
        let mut info = build_minimal_sandbox_info();
        info.provider = provider.map(str::to_owned);
        build_container_config(
            project_dir.to_str().unwrap(),
            &info,
            ContainerAgentSelection::new(tool, None),
            SandboxYolo { enabled: false },
            "test-instance-id",
            None,
            "",
        )
        .unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn vertex_adc_is_mounted_only_for_claude_with_the_flag_and_a_file() {
        const TARGET: &str = "/root/.config/gcloud/application_default_credentials.json";
        // (CLAUDE_CODE_USE_VERTEX, provider pick, tool, default ADC on disk, custom credential, mounted)
        let cases: &[(Option<&str>, Option<&str>, &str, bool, bool, bool)] = &[
            (Some("1"), None, "claude", true, false, true),
            (Some("1"), None, "claude", false, true, true),
            (Some("1"), None, "claude", true, true, true),
            (None, None, "claude", true, false, false),
            (Some("1"), None, "opencode", true, false, false),
            (Some(""), None, "claude", true, false, false),
            (Some("1"), None, "claude", false, false, false),
            // The pick outranks the host flag in both directions.
            (None, Some("vertex"), "claude", true, false, true),
            (Some("1"), Some("api"), "claude", true, false, false),
            (Some("1"), Some("bedrock"), "claude", true, false, false),
            (None, Some("vertex"), "opencode", true, false, false),
        ];

        for &(flag, provider, tool, write_default, write_custom, mounted) in cases {
            let label = format!("flag={flag:?} provider={provider:?} tool={tool}");
            let temp_home = TempDir::new().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp_home.path());
            match flag {
                Some(value) => std::env::set_var("CLAUDE_CODE_USE_VERTEX", value),
                None => std::env::remove_var("CLAUDE_CODE_USE_VERTEX"),
            }
            let default_adc = write_default.then(|| write_adc_at(temp_home.path()));
            let cred_dir = TempDir::new().unwrap();
            let custom = write_custom.then(|| {
                let path = cred_dir.path().join("custom-key.json");
                fs::write(&path, r#"{"type":"service_account"}"#).unwrap();
                path
            });
            match custom.as_ref() {
                Some(path) => std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", path),
                None => std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS"),
            }

            let project_dir = TempDir::new().unwrap();
            let config = run_build_for_vertex_test(tool, provider, project_dir.path());
            let mount = config.volumes.iter().find(|v| v.container_path == TARGET);
            assert_eq!(mount.is_some(), mounted, "{label}");
            if let Some(mount) = mount {
                let expected = custom.as_ref().or(default_adc.as_ref()).unwrap();
                assert_eq!(mount.host_path, expected.to_string_lossy(), "{label}");
                assert!(mount.read_only, "{label}");
            }
            std::env::remove_var("CLAUDE_CODE_USE_VERTEX");
            std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
        }
    }

    // --- named_volume_for tests ---

    /// The reporter's layout (#3742): a sibling-worktree session whose worktree
    /// moved from otari-worktrees/905 to otari-worktrees/rev-912. The main repo's
    /// mount does not move, so its volume must never be named.
    fn moved_config() -> ContainerConfig {
        ContainerConfig {
            working_dir: "/workspace/otari-worktrees/rev-912".to_string(),
            named_ignore_volumes: vec![
                NamedVolumeMount {
                    volume_name: named_volume_for("sess1", "/workspace/otari/target"),
                    container_path: "/workspace/otari/target".to_string(),
                },
                NamedVolumeMount {
                    volume_name: named_volume_for(
                        "sess1",
                        "/workspace/otari-worktrees/rev-912/target",
                    ),
                    container_path: "/workspace/otari-worktrees/rev-912/target".to_string(),
                },
            ],
            named_ignore_volumes_authoritative: true,
            ..Default::default()
        }
    }

    #[test]
    fn stranded_volumes_are_only_the_moved_paths_old_names() {
        // The literal suffix is the same `DefaultHasher` canary as in
        // `containers::runtime_base`: a toolchain bump that changed it would orphan
        // every existing named volume.
        const MOVED: &str = "aoe-vi-sess1-workspace-otari-worktrees-905-target-31ddd0322290";
        let moved_from = Some("/workspace/otari-worktrees/905");
        // The main repo's `**/bin` is absent from the host this run; its container
        // path did not move, so its volume is a live cache, not a strand.
        let mut unmounted_main = moved_config();
        unmounted_main.named_ignore_volumes.remove(0);
        // A worktree leaf that slugs to the repo's own name remaps onto the main
        // repo's volume, which the create is about to mount.
        let remap = ContainerConfig {
            working_dir: "/workspace/otari-worktrees/otari".to_string(),
            named_ignore_volumes: [
                "/workspace/otari/target",
                "/workspace/otari-worktrees/otari/target",
            ]
            .into_iter()
            .map(|path| NamedVolumeMount {
                volume_name: named_volume_for("sess1", path),
                container_path: path.to_string(),
            })
            .collect(),
            named_ignore_volumes_authoritative: true,
            ..Default::default()
        };
        // The workdir is provisional too, so the apparent move may be nothing but
        // a find_main_repo failure.
        let degraded = ContainerConfig {
            named_ignore_volumes_authoritative: false,
            ..moved_config()
        };

        for (case, config, previous_workdir, expected) in [
            ("a moved worktree", moved_config(), moved_from, vec![MOVED]),
            (
                "an unmounted unmoved mount",
                unmounted_main,
                moved_from,
                vec![MOVED],
            ),
            (
                "a remap onto a live volume",
                remap,
                Some("/workspace/otari"),
                vec![],
            ),
            (
                "the workdir did not move",
                moved_config(),
                Some("/workspace/otari-worktrees/rev-912"),
                vec![],
            ),
            ("no pinned workdir", moved_config(), None, vec![]),
            ("a degraded mount resolve", degraded, moved_from, vec![]),
        ] {
            assert_eq!(
                stranded_named_ignore_volumes(&config, "sess1", previous_workdir),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn named_volume_for_is_stable_prefixed_sanitized_and_distinct() {
        let base = named_volume_for("sess-abc123", "/workspace/node_modules");
        assert_eq!(
            base,
            named_volume_for("sess-abc123", "/workspace/node_modules")
        );
        assert!(base.starts_with("aoe-vi-sess-abc123-"));
        let long = "/workspace/a-very-long-directory-name-that-exceeds-40-chars-v";
        for (session, path) in [
            ("sess-abc123", "/workspace/.venv"),
            ("sess-bbb", "/workspace/node_modules"),
        ] {
            assert_ne!(base, named_volume_for(session, path), "{session} {path}");
        }
        // Long paths sharing a slug prefix are split by the hash suffix.
        assert_ne!(
            named_volume_for("sess-1", &format!("{long}1")),
            named_volume_for("sess-1", &format!("{long}2"))
        );
        let name = named_volume_for("sess-1", "/workspace/path with spaces/foo:bar");
        assert!(!name.contains(' ') && !name.contains(':'), "{name}");
        // Cleanup matches "aoe-vi-{id}-", so sess1 must not claim sess10's volumes.
        assert!(!named_volume_for("sess10", "/workspace/node_modules").starts_with("aoe-vi-sess1-"));
    }
    #[test]
    fn sandbox_stores_are_physically_isolated_per_instance() {
        let home = Path::new("/tmp/home");
        let declared = Path::new("/tmp/declared");
        let default_a = sandbox_store_dir("gemini", home, None, "instance-a")
            .unwrap()
            .unwrap();
        let default_b = sandbox_store_dir("gemini", home, None, "instance-b")
            .unwrap()
            .unwrap();
        let declared_a = sandbox_store_dir("gemini", home, Some(declared), "instance-a")
            .unwrap()
            .unwrap();
        let declared_b = sandbox_store_dir("gemini", home, Some(declared), "instance-b")
            .unwrap()
            .unwrap();

        assert_ne!(default_a, default_b);
        assert_ne!(declared_a, declared_b);
        assert_eq!(default_a, home.join(".gemini/sandbox-v2/instance-a"));
        assert_eq!(declared_a, declared.join("sandbox-v2/instance-a"));

        assert_eq!(
            sandbox_store_migration_paths("gemini", home, None, "instance-a").unwrap(),
            vec![(
                home.join(".gemini/sandbox"),
                home.join(".gemini/sandbox-v2/instance-a")
            )]
        );
        assert_eq!(
            sandbox_store_migration_paths("gemini", home, Some(declared), "instance-a").unwrap(),
            vec![(
                declared.join("sandbox"),
                declared.join("sandbox-v2/instance-a")
            )]
        );
        assert_eq!(
            sandbox_store_migration_paths("opencode", home, None, "instance-a")
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            sandbox_store_migration_paths("opencode", home, Some(declared), "instance-a")
                .unwrap()
                .len(),
            1,
            "a declared root shared by both OpenCode mounts must be copied once"
        );
    }
    #[test]
    fn managed_container_environment_rejects_conflicting_active_roots() {
        let literal = |key: &str, value: &str| EnvEntry::Literal {
            key: key.to_string(),
            value: value.to_string(),
        };
        let claude = crate::agents::get_agent("claude");
        let cursor = crate::agents::get_agent("cursor");
        let prime = crate::agents::get_agent("prime-agent");

        for (environment, agent, rejected_key) in [
            (vec![literal("HOME", "/home/user")], claude, "HOME"),
            (
                vec![
                    literal("HOME", "/root"),
                    literal("CLAUDE_CONFIG_DIR", "/other"),
                ],
                claude,
                "CLAUDE_CONFIG_DIR",
            ),
            (
                vec![
                    literal("HOME", "/root"),
                    literal("CURSOR_CONFIG_DIR", "/other"),
                ],
                cursor,
                "CURSOR_CONFIG_DIR",
            ),
            (
                vec![
                    literal("HOME", "/root"),
                    literal("PRIME_AGENT_CODING_AGENT_DIR", "/other"),
                ],
                prime,
                "PRIME_AGENT_CODING_AGENT_DIR",
            ),
        ] {
            let error = validate_managed_container_environment(
                &environment,
                agent,
                "/root",
                agent_config_mounts(),
            )
            .unwrap_err();
            assert!(error.to_string().contains(rejected_key));
            assert!(error
                .to_string()
                .contains("remove this sandbox environment"));
        }

        validate_managed_container_environment(
            &[
                literal("HOME", "/root"),
                literal("CLAUDE_CONFIG_DIR", "/root/.claude"),
            ],
            claude,
            "/root",
            agent_config_mounts(),
        )
        .unwrap();
        validate_managed_container_environment(
            &[
                literal("HOME", "/root"),
                literal("CURSOR_CONFIG_DIR", "/other"),
            ],
            claude,
            "/root",
            agent_config_mounts(),
        )
        .unwrap();
        validate_managed_container_environment(
            &[
                literal("HOME", "/root"),
                literal("PRIME_AGENT_CODING_AGENT_DIR", "/root/.prime/agent"),
            ],
            prime,
            "/root",
            agent_config_mounts(),
        )
        .unwrap();
    }
}
