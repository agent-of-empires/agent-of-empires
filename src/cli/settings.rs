//! CLI commands for inspecting resolved settings.

use anyhow::{bail, Result};
use clap::Subcommand;

use crate::session::config::settings_schema::{resolve, SettingSource};

#[derive(Subcommand)]
pub enum SettingsCommands {
    /// Explain where a setting's effective value comes from. KEY is a core
    /// `section.field` (e.g. `acp.default_agent`) or a plugin
    /// `plugin:<id>.<field>` (e.g. `plugin:acme.kit.retries`).
    /// Answers for the profile that `-p` or `AGENT_OF_EMPIRES_PROFILE` names, and from
    /// the global config alone without one.
    Explain {
        /// The setting key to explain.
        key: String,
    },
}

pub fn run(profile: &str, command: SettingsCommands) -> Result<()> {
    match command {
        SettingsCommands::Explain { key } => run_explain(profile, &key),
    }
}

fn source_label(source: &SettingSource) -> String {
    match source {
        SettingSource::Runtime { policy } => format!("runtime constraint ({policy})"),
        SettingSource::Profile { profile } => format!("profile value ({profile})"),
        SettingSource::User => "user value".to_string(),
        SettingSource::PluginDefault { plugin } => {
            format!("plugin default ({plugin}, declared, not yet applied at runtime)")
        }
        SettingSource::ManifestDefault { plugin } => format!("manifest default ({plugin})"),
        SettingSource::SchemaDefault => "schema default".to_string(),
    }
}

fn run_explain(profile: &str, key: &str) -> Result<()> {
    if !profile.is_empty() {
        crate::session::resolve_existing_profile(profile)?;
    }
    let probe = crate::session::probe_global_config();
    if let Some(err) = probe.load_err.as_deref() {
        eprintln!(
            "warning: config.toml failed to parse; its saved values are ignored.\n  file: {}\n  reason: {err}\n",
            crate::session::config_path_display()
        );
    } else if !probe.ignored_keys.is_empty() {
        eprintln!(
            "note: some keys in config.toml were not recognized and were ignored: {}\n",
            probe.ignored_keys.join(", ")
        );
    }
    if !profile.is_empty() {
        let probe = crate::session::probe_profile_config(profile);
        if let Some(err) = probe.load_err {
            eprintln!(
                "warning: the config of profile '{profile}' failed to load; its overrides are ignored.\n  reason: {err}\n"
            );
        } else if !probe.ignored_keys.is_empty() {
            eprintln!(
                "note: some keys in the config of profile '{profile}' were not recognized and were ignored: {}\n",
                probe.ignored_keys.join(", ")
            );
        }
    }

    let Some(resolved) = resolve(key, profile)? else {
        bail!("'{key}' is not a known setting. Use a core `section.field` or a `plugin:<id>.<field>` key.");
    };
    let value = serde_json::to_string(&resolved.value).unwrap_or_else(|_| "null".to_string());
    println!("{key} = {value}");
    println!("  source: {}", source_label(&resolved.source));
    if resolved.candidates.windows(2).any(|pair| {
        matches!(pair[0].source, SettingSource::Profile { .. })
            && pair[1].source == SettingSource::User
            && pair[0].value.is_object()
            && pair[1].value.is_object()
    }) {
        println!("  merged key by key with the user value");
    }
    println!("  candidates (highest precedence first):");
    for c in &resolved.candidates {
        let v = serde_json::to_string(&c.value).unwrap_or_else(|_| "null".to_string());
        println!("    - {}: {v}", source_label(&c.source));
    }
    Ok(())
}
