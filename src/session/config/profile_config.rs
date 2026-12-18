//! Profile-specific configuration with override support
//!
//! Profile configs allow per-profile overrides of global settings.
//! Fields set to None inherit from the global config.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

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
    #[cfg(test)]
    PROFILE_PARSES.with(|n| n.set(n.get() + 1));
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
    pub(crate) static PROFILE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    pub(crate) static RESOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

static CALLS: AtomicU64 = AtomicU64::new(0);
static PARSES: AtomicU64 = AtomicU64::new(0);
static LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
const LOG_INTERVAL_MS: u64 = 10_000;

fn count_call() {
    #[cfg(test)]
    RESOLVES.with(|n| n.set(n.get() + 1));
    let calls = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(0));
    let last = LAST_LOG_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= LOG_INTERVAL_MS
        && LAST_LOG_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::debug!(
            target: "session.config",
            calls,
            parses = PARSES.load(Ordering::Relaxed),
            "config resolves"
        );
    }
}

/// Global, state and profile config merged, parsed once per file-state change.
///
/// One entry per (config path, profile): a stamp change replaces the previous
/// snapshot rather than accumulating one full `Config` per historical edit.
pub(crate) fn resolved_config(profile: &str) -> Result<Arc<Config>> {
    use super::stamp::{settled, stamp, ConfigStamp};
    type Identity = (PathBuf, String);
    type Entry = ([ConfigStamp; 3], Arc<Config>);
    static MEMO: LazyLock<Mutex<HashMap<Identity, Entry>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let started = std::time::SystemTime::now();
    let path = super::config_path()?;
    let state = super::state_path()?;
    let profile_path = crate::session::get_profile_dir_path(profile)?.join("config.toml");
    let stamps_now = || [stamp(&path), stamp(&state), stamp(&profile_path)];
    let stamps = stamps_now();
    let identity = (path.clone(), profile.to_string());
    if let Some((cached, config)) = MEMO
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&identity)
    {
        if *cached == stamps {
            return Ok(config.clone());
        }
    }

    PARSES.fetch_add(1, Ordering::Relaxed);
    let global = Config::load()?;
    let profile_config = load_profile_config(profile)?;
    let mut config = merge_configs(global, &profile_config);
    apply_cityhall_overrides(&mut config);
    let config = Arc::new(config);
    if stamps_now() == stamps && settled(&stamps, started) {
        MEMO.lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(identity, (stamps, config.clone()));
    }
    Ok(config)
}

/// Load effective config for a profile (global + profile overrides merged)
pub fn resolve_config(profile: &str) -> Result<Config> {
    count_call();
    resolve_cached(profile)
}

fn resolve_cached(profile: &str) -> Result<Config> {
    let config = resolved_config(profile)?;
    // (Re)install the declarative status-rule registry from the effective
    // config. The status poll hot path never loads config, so this resolve,
    // which every polling surface passes through at startup, is where
    // `[[agents.<name>.status_rules]]` edits become visible.
    crate::tmux::status_rules::install_from_config(profile, &config);
    Ok(Config::clone(&config))
}

fn resolve_config_via(profile: &str, read: super::ReadFile) -> Result<Config> {
    #[cfg(test)]
    RESOLVES.with(|n| n.set(n.get() + 1));
    let global = Config::load_via(read)?;
    let profile_config = load_profile_config_via(profile, read)?;
    let mut config = merge_configs(global, &profile_config);
    apply_cityhall_overrides(&mut config);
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
    count_call();
    resolve_cached(profile)
        .unwrap_or_else(|error| fallback_config(profile, &error, &super::read_file))
}

pub(crate) fn resolve_config_or_warn_via(profile: &str, read: super::ReadFile) -> Config {
    resolve_config_via(profile, read).unwrap_or_else(|error| fallback_config(profile, &error, read))
}

fn fallback_config(profile: &str, error: &anyhow::Error, read: super::ReadFile) -> Config {
    tracing::warn!(target: "session.profile",
        "Failed to load config for profile '{}', using defaults: {error}",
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

    fn put(path: &std::path::Path, text: &str, age: u64) {
        crate::session::atomic_write(path, text.as_bytes()).unwrap();
        if age > 0 {
            crate::session::test_support::backdate_mtime(path, age);
        }
    }

    fn json_of(config: &Config) -> serde_json::Value {
        serde_json::to_value(config).unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn resolve_config_memoizes_each_file_and_never_caches_errors() {
        use crate::session::config::{config_path, state_path, LOAD_PARSES};
        use crate::session::test_support::isolate_app_dir;
        type Read = fn(&Config) -> String;
        let files: [(&str, Read); 3] = [
            ("default_profile = \"{}\"\n", |c| c.default_profile.clone()),
            ("last_seen_version = \"{}\"\n", |c| {
                c.app_state.last_seen_version.clone().unwrap_or_default()
            }),
            ("[session]\nsnooze_duration_minutes = {}\n", |c| {
                c.session.snooze_duration_minutes.to_string()
            }),
        ];
        let values = [("one", "two"), ("one", "two"), ("7", "8")];
        let parses = || {
            (
                LOAD_PARSES.with(|n| n.get()),
                PROFILE_PARSES.with(|n| n.get()),
            )
        };
        for (index, warn) in (0..3).flat_map(|i| [(i, false), (i, true)]) {
            let _home = isolate_app_dir();
            let paths = [
                config_path().unwrap(),
                state_path().unwrap(),
                get_profile_config_path("p").unwrap(),
            ];
            let (template, read) = files[index];
            let (one, two) = values[index];
            let render = |value: &str| template.replace("{}", value);
            let resolve = || {
                if warn {
                    Ok(resolve_config_or_warn("p"))
                } else {
                    resolve_config("p")
                }
            };
            let case = format!("{} warn={warn}", paths[index].display());
            put(&paths[0], "default_profile = \"base\"\n", 60);
            put(&paths[1], "last_seen_version = \"base\"\n", 60);
            put(&paths[2], "[session]\nsnooze_duration_minutes = 3\n", 60);

            put(&paths[index], &render(one), 61);
            let (load_before, profile_before) = parses();
            for _ in 0..2 {
                assert_eq!(read(&resolve().unwrap()), one, "{case}");
            }
            let (load_after, profile_after) = parses();
            assert_eq!(profile_after - profile_before, 1, "{case}: profile parses");
            assert!(load_after - load_before <= 1, "{case}: global parses");

            put(&paths[index], &render(two), 62);
            assert_eq!(read(&resolve().unwrap()), two, "{case}: edit seen");

            put(&paths[index], "broken = [\n", 63);
            let fallback = json_of(&resolve_config_or_warn_via(
                "p",
                &crate::session::config::read_file,
            ));
            for _ in 0..2 {
                match resolve() {
                    Ok(config) => assert_eq!(json_of(&config), fallback, "{case}"),
                    Err(_) => assert!(!warn, "{case}: error is not cached"),
                }
            }
            assert!(warn || resolve().is_err(), "{case}");
            put(&paths[index], &render(one), 64);
            assert_eq!(read(&resolve().unwrap()), one, "{case}: fix seen");

            let (_, profile_before) = parses();
            put(&paths[index], &render(two), 0);
            for _ in 0..2 {
                assert_eq!(read(&resolve().unwrap()), two, "{case}");
            }
            assert_eq!(
                parses().1 - profile_before,
                2,
                "{case}: fresh file reparses"
            );
            std::fs::write(&paths[index], render(one)).unwrap();
            assert_eq!(read(&resolve().unwrap()), one, "{case}: in-place edit");
        }
    }

    #[test]
    #[serial_test::serial]
    fn resolve_config_installs_profile_status_rules_after_a_failed_warn_resolve() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("p");
        let path = get_profile_config_path("p").unwrap();
        let rules = "[[agents.claude.status_rules]]\nstatus = \"waiting\"\ncontains = \"needle\"\n";
        let waits = || {
            crate::tmux::status_rules::detect("p", "claude", "needle")
                == Some(crate::session::Status::Waiting)
        };

        put(&path, rules, 60);
        resolve_config("p").unwrap();
        assert!(waits(), "rules installed");

        put(&path, "broken = [\n", 61);
        resolve_config_or_warn("p");
        assert!(!waits(), "fallback clears the profile's rules");

        put(&path, rules, 60);
        resolve_config("p").unwrap();
        assert!(waits(), "rules installed again");
    }
}
