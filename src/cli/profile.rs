//! `agent-of-empires profile` subcommands implementation

use anyhow::{bail, Result};
use clap::Subcommand;
use reqwest::Method;
use std::io::{self, Write};

use crate::daemon::transport::path_segment;

use crate::session;

#[derive(Subcommand)]
pub enum ProfileCommands {
    /// List all profiles
    #[command(alias = "ls")]
    List,

    /// Create a new profile
    #[command(alias = "new")]
    Create {
        /// Profile name: letters, digits, `_` and `-` only, at most 64
        /// characters; `all` is reserved
        name: String,
    },

    /// Delete a profile
    #[command(alias = "rm")]
    Delete {
        /// Profile name
        name: String,
    },

    /// Rename a profile
    #[command(alias = "mv")]
    Rename {
        /// Current profile name
        old_name: String,
        /// New profile name (same rules as `aoe profile create`)
        new_name: String,
    },

    /// Show or set default profile
    Default {
        /// Profile name (optional, shows current if not provided)
        name: Option<String>,
    },

    /// Show profile-derived values for scripts
    Show {
        /// Print the resolved status map for an agent
        #[arg(long = "status-map", value_name = "AGENT")]
        status_map: Option<String>,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },
}

#[tracing::instrument(target = "cli.session", skip_all)]
pub async fn run(profile: &str, command: Option<ProfileCommands>) -> Result<()> {
    match command {
        Some(ProfileCommands::List) | None => {
            bail!("internal error: runtime read reached local dispatch")
        }
        Some(ProfileCommands::Create { name }) => create_profile(&name).await,
        Some(ProfileCommands::Delete { name }) => delete_profile(&name).await,
        Some(ProfileCommands::Rename { old_name, new_name }) => {
            rename_profile(&old_name, &new_name).await
        }
        Some(ProfileCommands::Default { name }) => {
            if let Some(n) = name {
                set_default_profile(&n).await
            } else {
                show_default_profile().await
            }
        }
        Some(ProfileCommands::Show { status_map, json }) => {
            show_profile_value(profile, status_map.as_deref(), json).await
        }
    }
}

async fn create_profile(name: &str) -> Result<()> {
    let body = serde_json::json!({ "name": name });
    super::runtime_write(Method::POST, "/api/profiles", Some(body)).await?;
    println!("✓ Created profile: {}", name);
    println!("  Use with: aoe -p {}", name);
    Ok(())
}
async fn rename_profile(old_name: &str, new_name: &str) -> Result<()> {
    let path = format!("/api/profiles/{}/rename", path_segment(old_name)?);
    let body = serde_json::json!({ "new_name": new_name });
    super::runtime_write(Method::PATCH, &path, Some(body)).await?;
    println!("✓ Renamed profile: {} -> {}", old_name, new_name);
    Ok(())
}

async fn delete_profile(name: &str) -> Result<()> {
    print!(
        "Are you sure you want to delete profile '{}'? This will remove all sessions in this profile. [y/N] ",
        name
    );
    io::stdout().flush()?;

    let mut response = String::new();
    io::stdin().read_line(&mut response)?;

    if response.trim().to_lowercase() != "y" {
        println!("Cancelled.");
        return Ok(());
    }

    let path = format!("/api/profiles/{}", path_segment(name)?);
    super::runtime_write(Method::DELETE, &path, None).await?;
    println!("✓ Deleted profile: {}", name);
    Ok(())
}

async fn show_default_profile() -> Result<()> {
    println!(
        "Default profile: {}",
        session::config::resolve_default_profile()
    );
    Ok(())
}

async fn set_default_profile(name: &str) -> Result<()> {
    let body = serde_json::json!({ "name": name });
    super::runtime_write(Method::PATCH, "/api/default-profile", Some(body)).await?;
    println!("✓ Default profile set to: {}", name);
    Ok(())
}

async fn show_profile_value(profile: &str, status_map: Option<&str>, json: bool) -> Result<()> {
    let Some(agent) = status_map else {
        bail!("nothing to show; pass --status-map <agent>");
    };
    let effective_profile = session::resolve_existing_profile(profile)?;
    let config = session::config::profile_config::resolve_config(&effective_profile)?;

    if json {
        println!("{}", status_map_json(&config, agent)?);
    } else {
        for (event, status) in crate::agents::effective_status_map(&config, agent)? {
            println!("{} = {}", event, status.as_str());
        }
    }
    Ok(())
}

fn status_map_json(config: &session::Config, agent: &str) -> Result<String> {
    let map = crate::agents::effective_status_map(config, agent)?;
    Ok(serde_json::to_string_pretty(&map)?)
}

#[cfg(test)]
mod tests {
    use super::status_map_json;
    use crate::agents::HookStatus;
    use crate::session::Config;
    use std::collections::BTreeMap;

    #[test]
    #[serial_test::serial]
    fn status_map_json_contract() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::install_test_registry(Vec::new());
        let mut config = Config::default();
        config.agents.entry("qwen".into()).or_default().status_map = BTreeMap::from([
            ("Stop".into(), HookStatus::Error),
            ("SessionPaused".into(), HookStatus::Waiting),
        ]);
        let value: serde_json::Value =
            serde_json::from_str(&status_map_json(&config, "qwen").unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "Notification": "waiting", "PostToolUse": "running", "PreToolUse": "running",
                "SessionPaused": "waiting", "Stop": "error", "UserPromptSubmit": "running",
            })
        );
    }
}
