//! Profile-specific configuration with override support
//!
//! Profile configs allow per-profile overrides of global settings.
//! Fields set to None inherit from the global config.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::Config;
use crate::session::get_profile_dir;

/// Profile-specific settings, stored as a sparse override tree (#1692).
///
/// Every override is a section table keyed by config-section name (e.g.
/// `sandbox`, `acp`) mirroring the `Config` JSON shape; an absent key
/// inherits the global value. There are no typed per-section structs: a field
/// is overridable according to its `Config` schema descriptor, so adding one
/// never touches this file. Merging is the generic recursive
/// [`merge_configs_generic`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// Short, human-readable description of what this profile does.
    /// Surfaced as helper text in the new-session profile picker (TUI + web).
    /// Profile-only: there is no global counterpart to inherit from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Sparse overrides, keyed by config section. Flattened so the on-disk TOML
    /// keeps the historical `[section]` table layout (no migration needed).
    #[serde(flatten)]
    pub overrides: serde_json::Map<String, serde_json::Value>,
}

impl ProfileConfig {
    /// The overrides as a JSON object, ready to merge onto a serialized
    /// `Config`. Excludes the profile-only `description`.
    fn overrides_value(&self) -> serde_json::Value {
        serde_json::Value::Object(self.overrides.clone())
    }

    /// The profile's own `session.default_tool`; `None` when it inherits the global one.
    pub fn default_tool(&self) -> Option<&str> {
        self.overrides
            .get("session")?
            .get("default_tool")?
            .as_str()
            .filter(|tool| !tool.is_empty())
    }
}

/// Load profile-specific config. Returns empty config if file doesn't exist.
///
/// Pure read: never creates the profile directory. Goes through the
/// non-creating path resolver so a GET `/api/settings?profile=<unknown>`
/// (which the dashboard fires on mount before profiles resolve) does
/// not pollute `profiles/` with a stub directory.
pub fn load_profile_config(profile: &str) -> Result<ProfileConfig> {
    load_profile_config_via(profile, &super::read_file)
}

fn load_profile_config_via(profile: &str, read: super::ReadFile) -> Result<ProfileConfig> {
    let path = crate::session::get_profile_dir_path(profile)?.join("config.toml");
    let result = (|| {
        let Some(content) = super::read_optional_config(&path, read)? else {
            return Ok(ProfileConfig::default());
        };
        if content.trim().is_empty() {
            return Ok(ProfileConfig::default());
        }
        let config: ProfileConfig = toml::from_str(&content)?;
        // Type-check the overrides by merging onto a default Config. The sparse map
        // accepts any JSON, so a wrong-typed value (e.g. `worktree.enabled = "yes"`)
        // would otherwise only surface as a panic at merge time; reject it here so
        // the caller warns and falls back to defaults.
        validate_overrides_typecheck(&config.overrides_value())?;
        Ok(config)
    })();
    result.map_err(|error: anyhow::Error| error.context(crate::session::LoadSource(path)))
}

/// The profile's `[mcp.toggles]` alone, so an unrelated wrong-typed override does not hide it.
pub fn load_profile_mcp_toggles(
    profile: &str,
) -> Result<crate::session::mcp::mcp_toggle::McpToggles> {
    let path = crate::session::get_profile_dir_path(profile)?.join("config.toml");
    let result = (|| {
        let Some(content) = super::read_optional_config(&path, &super::read_file)? else {
            return Ok(Default::default());
        };
        if content.trim().is_empty() {
            return Ok(Default::default());
        }
        let table: toml::Table = toml::from_str(&content)?;
        let Some(mcp) = table.get("mcp") else {
            return Ok(Default::default());
        };
        let Some(mcp) = mcp.as_table() else {
            anyhow::bail!("[mcp] in the profile config is not a table");
        };
        match mcp.get("toggles") {
            None => Ok(Default::default()),
            Some(toggles) => Ok(toggles.clone().try_into()?),
        }
    })();
    result.map_err(|error: anyhow::Error| error.context(crate::session::LoadSource(path)))
}

/// Merge a sparse override object onto a full serialized `Config::default()`,
/// yielding the resolved JSON that would land in memory if this profile were
/// applied. Shared prelude for [`validate_overrides_typecheck`] (which
/// re-deserializes it into `Config` to type-check) and
/// [`profile_config_ignored_keys`] (which runs `serde_ignored` to enumerate
/// unknown keys).
fn merged_onto_default(overrides: &serde_json::Value) -> Result<serde_json::Value> {
    let mut base = serde_json::to_value(Config::default())?;
    crate::session::config::settings_schema::merge_json(&mut base, overrides);
    Ok(base)
}

/// Confirm a sparse override object deserializes back into a [`Config`] when
/// merged onto the defaults. Used at load time so a malformed override file is
/// a graceful error rather than a merge-time panic.
pub(super) fn validate_overrides_typecheck(overrides: &serde_json::Value) -> Result<()> {
    let base = merged_onto_default(overrides)?;
    serde_json::from_value::<Config>(base)
        .map_err(|e| anyhow::anyhow!("invalid override value: {e}"))?;
    Ok(())
}

/// Dotted paths of keys in this profile that `Config` does not recognize
/// (unknown struct fields at any depth), so a typo like `[sandbox] privildged
/// = true` surfaces instead of being silently dropped. Runs `serde_ignored`
/// against the profile's overrides merged onto a default `Config`; a raw
/// `serde_ignored::deserialize::<ProfileConfig>` would report nothing, since
/// `#[serde(flatten)] overrides` absorbs every unknown key as valid JSON.
/// Map-keyed sections (`agents`, `tools`, `plugins`, `session.custom_agents`,
/// `acp.acp_defaults`, ...) never flag because their keys are entries, not
/// struct fields; nested struct-field typos inside them still do. Takes the
/// already-loaded `ProfileConfig` so the caller does not read+parse the
/// profile file a second time.
pub(crate) fn profile_config_ignored_keys(cfg: &ProfileConfig) -> Vec<String> {
    overrides_ignored_keys(&cfg.overrides_value())
}

/// Dotted paths of keys in a sparse override object that `Config` does not
/// recognize. Shared by the profile probe above and the repo-config loader,
/// whose `#[serde(flatten)]` maps absorb unknown keys the same way.
pub(crate) fn overrides_ignored_keys(overrides: &serde_json::Value) -> Vec<String> {
    let Ok(base) = merged_onto_default(overrides) else {
        return Vec::new();
    };
    let mut ignored = Vec::new();
    let _ = serde_ignored::deserialize::<_, _, Config>(base, |path| {
        ignored.push(path.to_string());
    });
    ignored
}

/// Save profile-specific config, replacing the whole file. Callers holding a
/// possibly stale copy must go through [`update_profile_config`] instead.
pub fn save_profile_config(profile: &str, config: &ProfileConfig) -> Result<()> {
    let path = get_profile_config_path(profile)?;
    let content = toml::to_string_pretty(config)?;
    crate::session::atomic_write(&path, content.as_bytes())?;
    Ok(())
}

/// Sidecar lock in the profile directory serialising [`update_profile_config`].
const PROFILE_CONFIG_LOCK_FILENAME: &str = ".config.toml.lock";

/// Read-modify-write a profile's overrides under a cross-process `flock`.
///
/// `f` sees a fresh load taken after the lock is held, so edits it does not
/// touch keep whatever another writer committed. Nothing is written when `f`
/// or the type check of its result fails. Not reentrant: do not call it from
/// inside `f`.
pub fn update_profile_config<R>(
    profile: &str,
    f: impl FnOnce(&mut ProfileConfig) -> Result<R>,
) -> Result<R> {
    let dir = get_profile_dir(profile)?;
    let _flock = crate::session::acquire_storage_flock(&dir, PROFILE_CONFIG_LOCK_FILENAME)?;
    let mut config = load_profile_config(profile)?;
    let result = f(&mut config)?;
    validate_overrides_typecheck(&config.overrides_value())?;
    save_profile_config(profile, &config)?;
    Ok(result)
}

/// Get the path to a profile's config file. This goes through the
/// creating [`get_profile_dir`] because the only remaining caller is
/// [`save_profile_config`], which needs the directory to exist before
/// the atomic write.
pub fn get_profile_config_path(profile: &str) -> Result<std::path::PathBuf> {
    Ok(get_profile_dir(profile)?.join("config.toml"))
}

/// Check if a profile has any overrides set
pub fn profile_has_overrides(config: &ProfileConfig) -> bool {
    config.description.is_some() || !config.overrides.is_empty()
}

/// Force the config values CityHall client mode depends on when
/// `AOE_CITYHALL_MODE` is set. These are hidden from the CityHall settings UI,
/// so pinning them at config-resolution time is the single place they are set:
/// a high worker ceiling and worktree sessions enabled by default. Idempotent;
/// a no-op when the flag is unset. See #7. (Worktree path templates are left at
/// their defaults; sensible CityHall paths are TBD with the container work.)
pub fn apply_cityhall_overrides(config: &mut Config) {
    if std::env::var_os("AOE_CITYHALL_MODE").is_none() {
        return;
    }
    config.acp.max_concurrent_workers = 50;
    config.worktree.enabled = true;
}

#[cfg(test)]
thread_local! {
    pub(crate) static RESOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Load effective config for a profile (global + profile overrides merged)
pub fn resolve_config(profile: &str) -> Result<Config> {
    resolve_config_via(profile, &super::read_file)
}

fn resolve_config_via(profile: &str, read: super::ReadFile) -> Result<Config> {
    #[cfg(test)]
    RESOLVES.with(|n| n.set(n.get() + 1));
    let global = Config::load_via(read)?;
    let profile_config = load_profile_config_via(profile, read)?;
    let mut config = merge_configs(global, &profile_config);
    apply_cityhall_overrides(&mut config);
    // (Re)install the declarative status-rule registry from the effective
    // config. The status poll hot path never loads config, so this resolve,
    // which every polling surface passes through at startup, is where
    // `[[agents.<name>.status_rules]]` edits become visible.
    crate::tmux::status_rules::install_from_config(profile, &config);
    Ok(config)
}

/// The `mcp.access` a profile resolves to (global setting with the profile's override),
/// without the side effects of [`resolve_config`]. `None` when a config cannot be read, and a
/// profile that sets `inherit` keeps the global value.
pub fn mcp_access_for(profile: &str) -> Option<super::McpAccess> {
    let global = Config::load().ok()?;
    let profile_config = load_profile_config(profile).ok()?;
    let global_access = global.mcp.access;
    Some(match merge_configs(global, &profile_config).mcp.access {
        super::McpAccess::Inherit => global_access,
        level => level,
    })
}

/// Like [`resolve_config`], but logs a warning on failure instead of
/// propagating the error. A broken profile file falls back to the global
/// config; only a broken global config falls back to defaults.
pub fn resolve_config_or_warn(profile: &str) -> Config {
    resolve_config_or_warn_via(profile, &super::read_file)
}

pub(crate) fn resolve_config_or_warn_via(profile: &str, read: super::ReadFile) -> Config {
    match resolve_config_via(profile, read) {
        Ok(config) => config,
        Err(e) => {
            tracing::warn!(target: "session.profile",
                "Failed to load config for profile '{}', using defaults: {e}",
                profile
            );
            let mut fallback = match Config::load_via(read) {
                Ok(global) => merge_configs(global, &ProfileConfig::default()),
                Err(_) => Config::default(),
            };
            apply_cityhall_overrides(&mut fallback);
            // Keep the status-rule registry consistent with the config the
            // caller proceeds with: a failed resolve must not leave this
            // profile's rules from an earlier successful resolve installed.
            // Only this profile's entries are cleared; other profiles' rules
            // are untouched.
            crate::tmux::status_rules::install_from_config(profile, &fallback);
            fallback
        }
    }
}

/// Merge profile overrides, keeping schema-declared global-only fields, and the
/// unschematized global-only `keybinds` table, global.
pub fn merge_configs(global: Config, profile: &ProfileConfig) -> Config {
    let mut overrides = profile.overrides_value();
    for field in super::settings_schema::schema_ref() {
        if !field.profile_overridable {
            super::settings_schema::clear_path(&mut overrides, &field.section, &field.field);
        }
    }
    if let serde_json::Value::Object(map) = &mut overrides {
        map.remove("keybinds");
    }
    merge_configs_generic(&global, &overrides)
}

/// Generic single-source merge (#1692): serialize the global config to JSON,
/// apply the overrides as a sparse JSON merge (object keys recurse, scalars and
/// arrays replace), and deserialize back into a typed [`Config`].
///
/// This works for every section without per-field arms, so adding a config
/// field never touches a merge function. The deserialize is infallible in
/// practice because every override-writing path (file load, server PATCH, TUI)
/// type-checks against the schema first; see `validate_overrides_typecheck`.
pub fn merge_configs_generic(global: &Config, overrides: &serde_json::Value) -> Config {
    let mut base = serde_json::to_value(global).expect("Config serializes to JSON");
    crate::session::config::settings_schema::merge_json(&mut base, overrides);
    serde_json::from_value(base).expect("merged config deserializes")
}

/// Validate Docker volume format (`host:container[:options]`)
pub fn validate_volume_format(volume: &str) -> Result<(), String> {
    if volume.is_empty() {
        return Err("Volume cannot be empty".to_string());
    }

    let parts: Vec<&str> = volume.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err("Volume must be in format host:container[:options]".to_string());
    }

    if parts[0].is_empty() || parts[1].is_empty() {
        return Err("Host and container paths cannot be empty".to_string());
    }

    Ok(())
}

/// Validate a sandbox env entry: bare `KEY` or `KEY=VALUE`. The key is
/// letters, digits, and underscores and must not start with a digit; the
/// value (after `=`) is unconstrained. Mirrors the dashboard's client-side
/// check so the schema drives both surfaces.
pub fn validate_env_format(entry: &str) -> Result<(), String> {
    let re = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(=.*)?$").unwrap();
    if re.is_match(entry) {
        Ok(())
    } else {
        Err("Must be KEY or KEY=VALUE (letters, digits, underscores)".to_string())
    }
}

/// Validate a `host:container` port mapping (digits only on both sides, each a valid port).
pub fn validate_port_mapping_format(mapping: &str) -> Result<(), String> {
    let re = regex::Regex::new(r"^\d+:\d+$").unwrap();
    let in_range = mapping.split(':').all(|port| port.parse::<u16>().is_ok());
    if re.is_match(mapping) && in_range {
        Ok(())
    } else {
        Err("Must be port:port, ports up to 65535 (e.g. 3000:3000)".to_string())
    }
}

/// Validate a `sandbox.volume_ignores` entry: a relative path (or glob) under
/// the workspace. `:` would turn the mount into a host bind spec; an absolute
/// path or a `..` component would escape the workspace.
pub fn validate_volume_ignore_format(entry: &str) -> Result<(), String> {
    if entry.is_empty()
        || entry.starts_with('/')
        || entry.contains([':', '\0', '\\'])
        || entry.split('/').any(|part| part == "..")
    {
        return Err(
            "Must be a relative path inside the project, with no ':' or '..' (e.g. node_modules)"
                .to_string(),
        );
    }
    Ok(())
}

/// Validate a Linux capability name (`sandbox.cap_add` / `sandbox.cap_drop`).
pub fn validate_capability_format(cap: &str) -> Result<(), String> {
    let re = regex::Regex::new(r"^[A-Z][A-Z_]+$").unwrap();
    if re.is_match(cap) {
        Ok(())
    } else {
        Err("Must be a capability name, e.g. ALL, SYS_ADMIN, CAP_NET_RAW".to_string())
    }
}

/// Validate a `--security-opt` entry (`sandbox.security_opt`).
pub fn validate_security_opt_format(opt: &str) -> Result<(), String> {
    if opt.is_empty() || opt.chars().any(char::is_whitespace) || opt.starts_with('-') {
        return Err(
            "Must be a security option, e.g. seccomp=unconfined or no-new-privileges:true"
                .to_string(),
        );
    }
    Ok(())
}

/// Validate a container network mode (`sandbox.network`). Empty (unset),
/// `none`, `bridge`, or a named network matching Docker's network-name grammar
/// are accepted. `host` is rejected outright because sharing the host network
/// namespace defeats sandbox isolation, and the `container:`/`ns:` namespace
/// forms are rejected by the name grammar (they contain a colon).
pub fn validate_network_format(network: &str) -> Result<(), String> {
    if network.is_empty() {
        return Ok(());
    }
    if network.eq_ignore_ascii_case("host") {
        return Err("host network mode defeats sandbox isolation and is not allowed".to_string());
    }
    let re = regex::Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$").unwrap();
    if re.is_match(network) {
        Ok(())
    } else {
        Err("Must be 'none', 'bridge', or a network name".to_string())
    }
}

/// A systemd slice name template with `{profile}` and `{session}` as the only placeholders,
/// checked by the same rule the scope setup applies at runtime.
pub fn validate_systemd_slice(slice: &str) -> Result<(), String> {
    // An escaped profile or session id is never empty and never contains `-`, like `x`.
    if crate::process::systemd::valid_slice(
        &slice.replace("{profile}", "x").replace("{session}", "x"),
    ) {
        Ok(())
    } else {
        Err(
            "Must end in .slice, use only letters, digits and : . - _, have no empty part around a -, stay within 255 characters, with {profile} and {session} as the only placeholders (e.g. background-aoe-{profile}-{session}.slice)"
                .to_string(),
        )
    }
}

/// Validate Docker memory limit format (e.g., "512m", "2g")
pub fn validate_memory_limit(limit: &str) -> Result<(), String> {
    if limit.is_empty() {
        return Ok(());
    }

    // Require a unit suffix. A bare number is bytes to Docker, which is almost
    // never intended and falls below Docker's ~6MB floor anyway, so reject it
    // up front with a message that matches the field's "512m"/"8g" examples
    // (issue #2083 smoke test).
    let re = regex::Regex::new(r"^\d+[bkmgBKMG]$").unwrap();
    if re.is_match(limit) {
        Ok(())
    } else {
        Err("Memory limit must be a number followed by b, k, m, or g (e.g. 512m, 8g)".to_string())
    }
}

/// Validate check interval is positive
pub fn validate_check_interval(hours: u64) -> Result<(), String> {
    if hours == 0 {
        Err("Check interval must be greater than 0".to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Build a `ProfileConfig` from a sparse override object (the on-disk shape).
    fn profile_from(overrides: serde_json::Value) -> ProfileConfig {
        serde_json::from_value(overrides).expect("profile override deserializes")
    }

    #[test]
    fn validate_network_accepts_empty_none_bridge_and_named() {
        assert!(validate_network_format("").is_ok());
        assert!(validate_network_format("none").is_ok());
        assert!(validate_network_format("bridge").is_ok());
        assert!(validate_network_format("egress-proxy").is_ok());
        assert!(validate_network_format("my_net.1").is_ok());
    }

    #[test]
    fn validate_network_rejects_host_and_namespace_forms() {
        assert!(validate_network_format("host").is_err());
        assert!(validate_network_format("HOST").is_err());
        assert!(validate_network_format("container:abc").is_err());
        assert!(validate_network_format("ns:/var/run/netns/x").is_err());
        assert!(validate_network_format("has space").is_err());
    }

    #[test]
    fn test_profile_config_serialization_empty() {
        let config = ProfileConfig::default();
        let serialized = toml::to_string(&config).unwrap();
        // Empty config should serialize to empty (skip_serializing_if + empty map).
        assert!(serialized.trim().is_empty());
    }

    #[test]
    fn test_profile_config_serialization_partial() {
        let config = profile_from(json!({"updates": {"update_check_mode": "off"}}));
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("[updates]"));
        assert!(serialized.contains("update_check_mode = \"off\""));
    }

    #[test]
    fn test_profile_config_deserialization() {
        let toml = r#"
            [updates]
            update_check_mode = "off"

            [sandbox]
            enabled_by_default = true
        "#;

        let config: ProfileConfig = toml::from_str(toml).unwrap();
        let ov = serde_json::to_value(&config).unwrap();
        assert_eq!(ov["updates"]["update_check_mode"], json!("off"));
        assert_eq!(ov["sandbox"]["enabled_by_default"], json!(true));
    }

    #[test]
    fn test_merge_configs_no_overrides() {
        let global = Config::default();
        let profile = ProfileConfig::default();
        let merged = merge_configs(global.clone(), &profile);

        assert_eq!(
            merged.updates.update_check_mode,
            global.updates.update_check_mode
        );
        assert_eq!(merged.worktree.enabled, global.worktree.enabled);
    }

    #[test]
    fn test_merge_configs_with_overrides() {
        use crate::session::config::UpdateCheckMode;
        let global = Config::default();
        let profile = profile_from(json!({
            "updates": {"update_check_mode": "off"},
            "worktree": {"enabled": true},
        }));

        let merged = merge_configs(global, &profile);

        assert_eq!(merged.updates.update_check_mode, UpdateCheckMode::Off);
        // auto_update_plugins should retain the global default since it is
        // not overridden.
        assert!(!merged.updates.auto_update_plugins);
        assert!(merged.worktree.enabled);
    }

    #[test]
    fn test_merge_configs_with_status_hook_overrides() {
        let mut global = Config::default();
        global.status_hooks.enabled = false;
        global.status_hooks.on_waiting = Some("global-waiting".to_string());
        global.status_hooks.on_idle = Some("global-idle".to_string());

        let profile = profile_from(json!({
            "status_hooks": {"enabled": true, "on_waiting": "profile-waiting"}
        }));

        let merged = merge_configs(global, &profile);
        assert!(merged.status_hooks.enabled);
        assert_eq!(
            merged.status_hooks.on_waiting.as_deref(),
            Some("profile-waiting")
        );
        assert_eq!(merged.status_hooks.on_idle.as_deref(), Some("global-idle"));
    }

    #[test]
    fn test_merge_configs_with_agent_status_map_overrides() {
        let mut global = Config::default();
        global
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_map
            .insert("Stop".to_string(), crate::agents::HookStatus::Idle);
        global
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_map
            .insert("PreToolUse".to_string(), crate::agents::HookStatus::Running);

        let profile = profile_from(json!({
            "agents": {"claude": {"status_map": {"Stop": "error"}}}
        }));

        let merged = merge_configs(global, &profile);
        let status_map = &merged.agents["claude"].status_map;
        assert_eq!(
            status_map.get("PreToolUse"),
            Some(&crate::agents::HookStatus::Running)
        );
        assert_eq!(
            status_map.get("Stop"),
            Some(&crate::agents::HookStatus::Error)
        );
    }

    #[test]
    fn default_tool_is_only_the_profiles_own() {
        let cases = [
            (json!({}), None),
            (json!({"session": {"yolo_mode_default": true}}), None),
            (json!({"session": {"default_tool": ""}}), None),
            (json!({"session": {"default_tool": "codex"}}), Some("codex")),
        ];
        for (overrides, want) in cases {
            assert_eq!(
                profile_from(overrides.clone()).default_tool(),
                want,
                "{overrides}"
            );
        }
    }

    #[test]
    fn test_profile_has_overrides() {
        let empty = ProfileConfig::default();
        assert!(!profile_has_overrides(&empty));

        let with_override = profile_from(json!({"theme": {"name": "dark"}}));
        assert!(profile_has_overrides(&with_override));
    }

    #[test]
    fn test_validate_volume_format() {
        assert!(validate_volume_format("/host:/container").is_ok());
        assert!(validate_volume_format("/host:/container:ro").is_ok());
        assert!(validate_volume_format("").is_err());
        assert!(validate_volume_format("/only-one").is_err());
        assert!(validate_volume_format(":/container").is_err());
        assert!(validate_volume_format("/host:").is_err());
    }

    #[test]
    fn test_validate_memory_limit() {
        assert!(validate_memory_limit("").is_ok()); // empty == no limit
        assert!(validate_memory_limit("512m").is_ok());
        assert!(validate_memory_limit("2g").is_ok());
        assert!(validate_memory_limit("8G").is_ok());
        // A unit suffix is required: a bare number (bytes to Docker) is rejected.
        assert!(validate_memory_limit("1024").is_err());
        assert!(validate_memory_limit("12").is_err());
        assert!(validate_memory_limit("invalid").is_err());
        assert!(validate_memory_limit("512mb").is_err());
    }

    #[test]
    fn test_validate_check_interval() {
        assert!(validate_check_interval(1).is_ok());
        assert!(validate_check_interval(24).is_ok());
        assert!(validate_check_interval(0).is_err());
    }

    /// A profile's `[tmux]` block overrides per field and inherits the rest.
    /// One table rather than a test per field: the merge is generic over the
    /// sparse JSON, so the interesting axis is which keys the profile carries.
    #[test]
    fn test_merge_configs_tmux_setting_overrides() {
        use crate::session::config::TmuxSettingMode::{Auto, Disabled, Enabled};
        let default = Config::default();
        assert_eq!(
            (
                default.tmux.status_bar,
                default.tmux.mouse,
                default.tmux.clipboard
            ),
            (Auto, Auto, Auto)
        );

        // (global status_bar/mouse/clipboard, profile block, expected merged)
        let cases = [
            (
                (Auto, Auto, Auto),
                json!({"tmux": {"mouse": "enabled"}}),
                (Auto, Enabled, Auto),
            ),
            (
                (Auto, Enabled, Auto),
                json!({"tmux": {"mouse": "disabled"}}),
                (Auto, Disabled, Auto),
            ),
            // Keys the profile omits inherit the global value rather than
            // reverting to the field default.
            (
                (Auto, Enabled, Enabled),
                json!({"tmux": {"status_bar": "enabled"}}),
                (Enabled, Enabled, Enabled),
            ),
            (
                (Auto, Auto, Enabled),
                json!({"tmux": {"clipboard": "disabled"}}),
                (Auto, Auto, Disabled),
            ),
            // An unrelated section in the profile leaves `[tmux]` alone.
            (
                (Enabled, Enabled, Enabled),
                json!({"session": {"auto_yes": true}}),
                (Enabled, Enabled, Enabled),
            ),
        ];
        for ((status_bar, mouse, clipboard), block, expected) in cases {
            let mut global = Config::default();
            global.tmux.status_bar = status_bar;
            global.tmux.mouse = mouse;
            global.tmux.clipboard = clipboard;
            let merged = merge_configs(global, &profile_from(block.clone()));
            assert_eq!(
                (
                    merged.tmux.status_bar,
                    merged.tmux.mouse,
                    merged.tmux.clipboard
                ),
                expected,
                "{block}"
            );
        }
    }

    /// #3207: [`resolve_tmux_setting`] must read the config it is handed, so a
    /// call site passing the profile-merged config gets the profile's answer.
    /// The resolvers used to call `Config::load_or_warn()` internally, which
    /// made a profile `[tmux]` block inert no matter what a caller resolved.
    /// `Enabled` / `Disabled` are used rather than `Auto` so the assertions do
    /// not depend on whether the host has a `~/.tmux.conf`.
    ///
    /// Iterates [`TmuxSetting::ALL`], so a new managed option is covered by
    /// this invariant without editing the loop. The setup above stays manual
    /// per field: it has to name the `[tmux]` keys it flips. Without it a new
    /// row would resolve as `Auto`, the profile assertion (== `ForceOff`)
    /// would fail deterministically (Auto is never ForceOff), and the global
    /// one (== `Apply`) would additionally depend on the host's tmux config.
    #[test]
    #[serial_test::serial]
    fn test_tmux_decisions_follow_the_config_they_are_given() {
        use crate::session::config::{
            resolve_tmux_setting, TmuxSetting, TmuxSettingAction, TmuxSettingMode,
        };
        // The resolver probes the user's tmux config on every call, even for
        // explicit modes; isolate HOME so the probe stays off the real files.
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(tmp.path());
        let mut global = Config::default();
        global.tmux.mouse = TmuxSettingMode::Enabled;
        global.tmux.status_bar = TmuxSettingMode::Enabled;
        global.tmux.clipboard = TmuxSettingMode::Enabled;

        let profile = profile_from(json!({
            "tmux": {"mouse": "disabled", "status_bar": "disabled", "clipboard": "disabled"}
        }));
        let merged = merge_configs(global.clone(), &profile);

        for setting in TmuxSetting::ALL {
            assert_eq!(
                resolve_tmux_setting(setting, &global),
                TmuxSettingAction::Apply,
                "{setting:?} global"
            );
            assert_eq!(
                resolve_tmux_setting(setting, &merged),
                TmuxSettingAction::ForceOff,
                "{setting:?} profile"
            );
        }
    }

    #[test]
    fn test_merge_configs_with_volume_ignores_override() {
        let global = Config::default();
        assert!(global.sandbox.volume_ignores.is_empty());

        let profile =
            profile_from(json!({"sandbox": {"volume_ignores": ["target", "node_modules"]}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(
            merged.sandbox.volume_ignores,
            vec!["target", "node_modules"]
        );
    }

    #[test]
    fn test_merge_configs_volume_ignores_inherits_when_not_overridden() {
        let mut global = Config::default();
        global.sandbox.volume_ignores = vec!["target".to_string()];

        let profile = profile_from(json!({"sandbox": {"enabled_by_default": true}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.sandbox.volume_ignores, vec!["target"]);
        assert!(merged.sandbox.enabled_by_default);
    }

    #[test]
    fn test_volume_ignores_override_serialization() {
        let config = profile_from(json!({"sandbox": {"volume_ignores": ["target", ".venv"]}}));
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("volume_ignores"));

        let deserialized: ProfileConfig = toml::from_str(&serialized).unwrap();
        let ov = serde_json::to_value(&deserialized).unwrap();
        assert_eq!(ov["sandbox"]["volume_ignores"], json!(["target", ".venv"]));
    }

    #[test]
    fn test_tmux_config_override_serialization() {
        let config = profile_from(json!({
            "tmux": {"status_bar": "enabled", "mouse": "enabled", "clipboard": "enabled"}
        }));
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("[tmux]"));
        assert!(serialized.contains(r#"mouse = "enabled""#));

        let deserialized: ProfileConfig = toml::from_str(&serialized).unwrap();
        let ov = serde_json::to_value(&deserialized).unwrap();
        assert_eq!(ov["tmux"]["mouse"], json!("enabled"));
    }

    #[test]
    fn test_merge_configs_keeps_global_only_fields() {
        use crate::session::config::SidebarPosition;

        let mut global = Config::default();
        global.theme.name = "catppuccin-latte".to_string();
        global.session.sidebar_position = SidebarPosition::Right;
        global.session.plugin_staging_sandbox = true;
        let profile = profile_from(json!({
            "session": {
                "sidebar_position": "left",
                "snooze_duration_minutes": 12,
                "plugin_staging_sandbox": false
            },
            "theme": {"name": "tokyo-night", "idle_decay_minutes": 20}
        }));

        let merged = merge_configs(global, &profile);

        assert_eq!(merged.theme.name, "catppuccin-latte");
        assert_eq!(merged.session.sidebar_position, SidebarPosition::Right);
        assert!(merged.session.plugin_staging_sandbox);
        assert_eq!(merged.session.snooze_duration_minutes, 12);
        assert_eq!(merged.theme.idle_decay_minutes, 20);
    }

    #[test]
    fn test_sandbox_override_string_shorthand() {
        // Regression: a single string stands in for a one-element list, coerced
        // by the target `SandboxConfig`'s `string_or_vec` deserializer on merge.
        let toml = r#"
            [sandbox]
            environment = "ANTHROPIC_API_KEY"
            extra_volumes = "/data:/data:ro"
            volume_ignores = "node_modules"
            port_mappings = "3000:3000"
        "#;
        let config: ProfileConfig = toml::from_str(toml).unwrap();
        let merged = merge_configs(Config::default(), &config);
        assert_eq!(merged.sandbox.environment, vec!["ANTHROPIC_API_KEY"]);
        assert_eq!(merged.sandbox.extra_volumes, vec!["/data:/data:ro"]);
        assert_eq!(merged.sandbox.volume_ignores, vec!["node_modules"]);
        assert_eq!(merged.sandbox.port_mappings, vec!["3000:3000"]);
    }

    #[test]
    fn test_hooks_override_string_shorthand() {
        // Regression: HooksConfig accepts a plain string, coerced on merge.
        let toml = r#"
            [hooks]
            on_create = "npm install"
            on_launch = "npm start"
        "#;
        let config: ProfileConfig = toml::from_str(toml).unwrap();
        let merged = merge_configs(Config::default(), &config);
        assert_eq!(merged.hooks.on_create, vec!["npm install"]);
        assert_eq!(merged.hooks.on_launch, vec!["npm start"]);
    }

    #[test]
    fn test_environment_override_round_trips() {
        let toml_in = r#"
            environment = ["CLAUDE_CONFIG_DIR=/home/me/.claude-accounts/work", "GH_TOKEN"]
        "#;
        let config: ProfileConfig = toml::from_str(toml_in).unwrap();
        let merged = merge_configs(Config::default(), &config);
        assert_eq!(
            merged.environment,
            vec![
                "CLAUDE_CONFIG_DIR=/home/me/.claude-accounts/work".to_string(),
                "GH_TOKEN".to_string(),
            ]
        );

        let out = toml::to_string_pretty(&config).unwrap();
        assert!(out.contains("CLAUDE_CONFIG_DIR=/home/me/.claude-accounts/work"));
        assert!(out.contains("GH_TOKEN"));
    }

    #[test]
    fn test_environment_string_shorthand_deserializes() {
        // A single string stands in for a one-element list, coerced on merge.
        let toml_in = r#"environment = "FOO=bar""#;
        let config: ProfileConfig = toml::from_str(toml_in).unwrap();
        let merged = merge_configs(Config::default(), &config);
        assert_eq!(merged.environment, vec!["FOO=bar".to_string()]);
    }

    #[test]
    fn test_environment_override_promotes_profile_has_overrides() {
        let profile = ProfileConfig::default();
        assert!(!profile_has_overrides(&profile));
        let profile = profile_from(json!({"environment": ["FOO=bar"]}));
        assert!(profile_has_overrides(&profile));
    }

    #[test]
    fn test_merge_configs_replaces_global_environment() {
        let global = Config {
            environment: vec!["FROM_GLOBAL=1".to_string()],
            ..Default::default()
        };
        let profile = profile_from(json!({"environment": ["FROM_PROFILE=2"]}));
        let merged = merge_configs(global, &profile);
        // Profile env replaces (matches sandbox.environment semantics).
        assert_eq!(merged.environment, vec!["FROM_PROFILE=2".to_string()]);
    }

    #[test]
    fn profile_keybinds_never_replace_the_global_table() {
        let global = Config {
            keybinds: [("delete".to_string(), vec!["F2".to_string()])].into(),
            ..Default::default()
        };
        let profile: ProfileConfig = toml::from_str("[keybinds]\ndelete = []\n").unwrap();
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.keybinds["delete"], vec!["F2".to_string()]);
    }

    #[test]
    fn test_description_round_trips() {
        let toml_in = r#"description = "Read-only review profile""#;
        let config: ProfileConfig = toml::from_str(toml_in).unwrap();
        assert_eq!(
            config.description.as_deref(),
            Some("Read-only review profile"),
        );

        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("Read-only review profile"));
    }

    #[test]
    fn test_description_default_is_none() {
        let config = ProfileConfig::default();
        assert!(config.description.is_none());
        let serialized = toml::to_string(&config).unwrap();
        assert!(serialized.trim().is_empty());
    }

    #[test]
    fn test_description_promotes_profile_has_overrides() {
        let mut profile = ProfileConfig::default();
        assert!(!profile_has_overrides(&profile));
        profile.description = Some("My profile".to_string());
        assert!(profile_has_overrides(&profile));
    }

    #[test]
    fn test_merge_configs_inherits_global_environment_when_profile_none() {
        let global = Config {
            environment: vec!["FROM_GLOBAL=1".to_string()],
            ..Default::default()
        };
        let profile = ProfileConfig::default();
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.environment, vec!["FROM_GLOBAL=1".to_string()]);
    }

    // Replace (not extend) semantics for the Vec sandbox overrides.
    #[test]
    fn test_merge_configs_replaces_extra_volumes() {
        let mut global = Config::default();
        global.sandbox.extra_volumes = vec!["/from-global:/g".to_string()];

        let profile = profile_from(json!({"sandbox": {"extra_volumes": ["/from-profile:/p"]}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.sandbox.extra_volumes, vec!["/from-profile:/p"]);
    }

    #[test]
    fn test_merge_configs_extra_volumes_inherits_when_none() {
        let mut global = Config::default();
        global.sandbox.extra_volumes = vec!["/from-global:/g".to_string()];

        let profile = profile_from(json!({"sandbox": {"enabled_by_default": true}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.sandbox.extra_volumes, vec!["/from-global:/g"]);
    }

    #[test]
    fn test_merge_configs_replaces_port_mappings() {
        let mut global = Config::default();
        global.sandbox.port_mappings = vec!["3000:3000".to_string()];

        let profile =
            profile_from(json!({"sandbox": {"port_mappings": ["8080:8080", "9090:9090"]}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.sandbox.port_mappings, vec!["8080:8080", "9090:9090"]);
    }

    #[test]
    fn test_merge_configs_port_mappings_inherits_when_none() {
        let mut global = Config::default();
        global.sandbox.port_mappings = vec!["3000:3000".to_string()];

        let profile = profile_from(json!({"sandbox": {"cpu_limit": "2"}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.sandbox.port_mappings, vec!["3000:3000"]);
    }

    #[test]
    fn test_merge_configs_with_acp_overrides() {
        let global = Config::default();

        let profile = profile_from(json!({"acp": {
            "default_agent": "claude-code",
            "replay_events": 1024,
            "node_path": "/opt/node",
        }}));

        let merged = merge_configs(global, &profile);
        assert_eq!(merged.acp.default_agent.as_deref(), Some("claude-code"));
        assert_eq!(merged.acp.replay_events, 1024);
        assert_eq!(merged.acp.node_path, "/opt/node");
        // Not overridden: inherits global default.
        assert!(merged.acp.show_tool_durations);
    }

    #[test]
    #[serial_test::serial]
    fn mcp_access_keeps_the_global_level_on_profile_inherit_and_fails_closed() {
        use crate::session::config::McpAccess::{Full, Tree};
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| config.mcp.access = Full).unwrap();
        assert_eq!(mcp_access_for("work"), Some(Full), "no profile override");

        save_profile_config("work", &profile_from(json!({"mcp": {"access": "inherit"}}))).unwrap();
        assert_eq!(
            mcp_access_for("work"),
            Some(Full),
            "explicit inherit defers upward"
        );

        save_profile_config("work", &profile_from(json!({"mcp": {"access": "tree"}}))).unwrap();
        assert_eq!(mcp_access_for("work"), Some(Tree), "an explicit level wins");

        std::fs::write(get_profile_config_path("work").unwrap(), "mcp = [").unwrap();
        assert_eq!(
            mcp_access_for("work"),
            None,
            "an unreadable profile resolves to nothing"
        );
    }

    #[test]
    fn profile_cannot_override_the_daemon_wide_worker_cap() {
        let mut global = Config::default();
        global.acp.max_concurrent_workers = 7;

        let profile = profile_from(json!({"acp": {"max_concurrent_workers": 1}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.acp.max_concurrent_workers, 7);
    }

    #[test]
    fn test_merge_configs_acp_inherits_when_none() {
        let mut global = Config::default();
        global.acp.default_agent = Some("from-global".to_string());
        global.acp.max_concurrent_workers = 7;

        let profile = profile_from(json!({"acp": {"replay_events": 42}}));
        let merged = merge_configs(global, &profile);
        assert_eq!(merged.acp.replay_events, 42);
        assert_eq!(merged.acp.default_agent.as_deref(), Some("from-global"));
        assert_eq!(merged.acp.max_concurrent_workers, 7);
    }

    // #7: CityHall overrides pin the worker ceiling and worktree default, but
    // only when AOE_CITYHALL_MODE is set. Serial because it toggles a process
    // env var.
    #[test]
    #[serial_test::serial]
    fn cityhall_overrides_gate_on_the_env_flag() {
        let guard = crate::session::test_support::EnvGuard::unset(&["AOE_CITYHALL_MODE"]);
        let mut off = Config::default();
        off.worktree.enabled = false;
        apply_cityhall_overrides(&mut off);
        assert!(!off.worktree.enabled, "no override without the flag");

        let _guard = guard.and_set("AOE_CITYHALL_MODE", "1");
        let mut on = Config::default();
        apply_cityhall_overrides(&mut on);
        assert_eq!(on.acp.max_concurrent_workers, 50);
        assert!(on.worktree.enabled);
    }

    /// A malformed profile file must not discard the valid global config.
    #[test]
    #[serial_test::serial]
    fn resolve_config_or_warn_keeps_global_when_profile_is_malformed() {
        let temp = tempfile::TempDir::new().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::session::config::update_config(|c| {
            c.session.confirm_before_quit = false;
            c.theme.name = "rose-pine".to_string();
        })
        .unwrap();
        let profile_dir = crate::session::get_profile_dir("broken").unwrap();
        std::fs::write(profile_dir.join("config.toml"), "[session\n").unwrap();

        let config = resolve_config_or_warn("broken");
        assert!(!config.session.confirm_before_quit);
        assert_eq!(config.theme.name, "rose-pine");
    }
    fn set_leaf(profile: &mut ProfileConfig, section: &str, field: &str, value: serde_json::Value) {
        profile
            .overrides
            .entry(section.to_string())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .unwrap()
            .insert(field.to_string(), value);
    }

    /// A writer that read the profile before another committed must still see that commit:
    /// the read happens under the lock, so disjoint leaves from two writers both survive.
    #[test]
    #[serial_test::serial]
    fn update_profile_config_keeps_disjoint_writers_edits() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel();

        let first = std::thread::spawn(move || {
            update_profile_config("work", |p| {
                inside_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                set_leaf(p, "sound", "enabled", json!(true));
                Ok(())
            })
            .unwrap();
        });
        inside_rx.recv().unwrap();

        // Writes the way the TUI does: only the leaves changed since it opened.
        let second = std::thread::spawn(move || {
            let baseline = json!({});
            let edited = json!({"sound": {"on_error": "alert"}});
            started_tx.send(()).unwrap();
            update_profile_config("work", |p| {
                let mut fresh = serde_json::to_value(&*p)?;
                crate::session::config::settings_schema::apply_changed_leaves(
                    &mut fresh, &baseline, &edited,
                );
                *p = serde_json::from_value(fresh)?;
                Ok(())
            })
            .unwrap();
        });
        started_rx.recv().unwrap();
        go_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();

        let saved = load_profile_config("work").unwrap();
        assert_eq!(saved.overrides["sound"]["enabled"], json!(true));
        assert_eq!(saved.overrides["sound"]["on_error"], json!("alert"));
    }

    #[test]
    #[serial_test::serial]
    fn update_profile_config_writes_nothing_when_the_update_fails() {
        let _guard = crate::session::test_support::isolate_app_dir();
        update_profile_config("work", |p| {
            set_leaf(p, "sound", "enabled", json!(true));
            Ok(())
        })
        .unwrap();

        let failed = update_profile_config::<()>("work", |p| {
            set_leaf(p, "diff", "split_view", json!(false));
            anyhow::bail!("boom")
        });
        assert!(failed.is_err());
        let mistyped = update_profile_config("work", |p| {
            set_leaf(p, "sound", "enabled", json!("yes"));
            Ok(())
        });
        assert!(mistyped.is_err());

        let saved = load_profile_config("work").unwrap();
        assert_eq!(saved.overrides["sound"]["enabled"], json!(true));
        assert!(saved.overrides.get("diff").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn update_profile_config_leaves_a_wrong_typed_file_untouched() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let path = get_profile_config_path("work").unwrap();
        let original = "# keep me\n\n[sound]\n  enabled   =   \"yes\" # trailing\n";
        std::fs::write(&path, original).unwrap();

        let result = update_profile_config("work", |p| {
            set_leaf(p, "diff", "split_view", json!(false));
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }
}
