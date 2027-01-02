//! `agent-of-empires agents` command implementation

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};

use crate::session::config::SessionConfig;
use crate::session::{load_profile_config, merge_configs, Config};

#[derive(Args)]
pub struct AgentsArgs {
    /// Print supported agents and onboarding metadata as JSON
    #[arg(long)]
    pub json: bool,

    /// Internal catalog request from the Mac app; it does not count as CLI usage
    #[arg(long, hide = true)]
    pub internal_catalog: bool,

    #[command(subcommand)]
    pub command: Option<AgentsCommand>,
}

#[derive(Subcommand)]
pub enum AgentsCommand {
    /// Evaluate a detection manifest over a saved pane capture
    #[command(hide = true)]
    Detect(DetectArgs),
}

#[derive(Args)]
pub struct DetectArgs {
    /// Detection manifest (TOML)
    #[arg(long)]
    manifest: PathBuf,
    /// Pane capture to evaluate; ANSI escapes are stripped
    #[arg(long)]
    pane: PathBuf,
    /// Hook status file contents (`idle`, `running`, `waiting`, `error`); its mtime sets the age
    #[arg(long)]
    hook: Option<PathBuf>,
    /// OSC terminal title
    #[arg(long, default_value = "")]
    osc_title: String,
    /// Print the verdict as JSON
    #[arg(long)]
    json: bool,
}

#[derive(serde::Serialize)]
struct AgentJson {
    id: String,
    display_name: String,
    command: String,
    executable: String,
    install_hint: String,
    sign_in_command: String,
    sign_in_argv: Vec<String>,
    credential_paths: Vec<String>,
    keychain_service: Option<String>,
    auth_state_may_be_elsewhere: bool,
}

fn argv(command: &str) -> Vec<String> {
    shell_words::split(command)
        .ok()
        .filter(|words| !words.is_empty())
        .unwrap_or_else(|| vec![command.to_string()])
}

fn agents_json(profile: &str) -> Result<Vec<AgentJson>> {
    let config = session_config(profile)?;
    let mut agents = Vec::new();
    for agent in crate::agents::listed_agents() {
        let sign_in = agent.sign_in_command.unwrap_or(agent.binary);
        agents.push(AgentJson {
            id: agent.name.to_string(),
            display_name: agent.display_name.to_string(),
            command: agent.binary.to_string(),
            executable: agent.binary.to_string(),
            install_hint: agent.install_hint.to_string(),
            sign_in_command: sign_in.to_string(),
            sign_in_argv: argv(sign_in),
            credential_paths: agent
                .credential_files
                .iter()
                .map(|path| (*path).to_string())
                .collect(),
            keychain_service: agent.keychain_service.map(str::to_string),
            auth_state_may_be_elsewhere: agent.auth_state_may_be_elsewhere,
        });
    }
    let registry = crate::plugin::registry();
    let plugin_agents = crate::plugin::agent_integration::catalog(
        &registry,
        crate::agents::builtin_tool_names(),
        config
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str()),
    );
    for agent in &plugin_agents {
        let label = crate::agents::labels_for(agent.tool);
        let display_name = label
            .as_ref()
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| agent.display_name.to_string());
        let install_hint = label.map(|(_, hint)| hint).unwrap_or_default();
        let fallback = crate::plugin::bundled_agents::definition(agent.tool);
        let sign_in = agent
            .sign_in
            .map(|sign_in| sign_in.command.as_str())
            .or_else(|| fallback.and_then(|agent| agent.sign_in_command))
            .unwrap_or(agent.command);
        // Keep the declared executable path so onboarding can run a plugin
        // command such as `/opt/agents/bin/acmebot` directly.
        let executable = executable_word(agent.command);
        let auth_state = agent
            .sign_in
            .and_then(|sign_in| sign_in.auth_state.as_ref());
        let (credential_paths, keychain_service, auth_state_may_be_elsewhere) =
            if let Some(state) = auth_state {
                (
                    state.credential_files.clone(),
                    state.keychain_service.clone(),
                    false,
                )
            } else if let Some(agent) = fallback {
                (
                    agent
                        .credential_files
                        .iter()
                        .map(|path| (*path).to_string())
                        .collect(),
                    agent.keychain_service.map(str::to_string),
                    agent.auth_state_may_be_elsewhere,
                )
            } else {
                (Vec::new(), None, false)
            };
        agents.push(AgentJson {
            id: agent.tool.to_string(),
            display_name,
            command: agent.command.to_string(),
            executable,
            install_hint,
            sign_in_command: sign_in.to_string(),
            sign_in_argv: argv(sign_in),
            credential_paths,
            keychain_service,
            auth_state_may_be_elsewhere,
        });
    }
    let mut custom_agents: Vec<_> = config
        .custom_agents
        .iter()
        .filter(|(name, command)| {
            !name.trim().is_empty()
                && !command.trim().is_empty()
                && !crate::agents::listed_agents().any(|agent| agent.name == name.as_str())
        })
        .collect();
    custom_agents.sort_by(|left, right| left.0.cmp(right.0));
    for (name, command) in custom_agents {
        agents.push(AgentJson {
            id: name.clone(),
            display_name: name.clone(),
            command: command.clone(),
            executable: executable_word(command),
            install_hint: String::new(),
            sign_in_command: command.clone(),
            sign_in_argv: argv(command),
            credential_paths: Vec::new(),
            keychain_service: None,
            auth_state_may_be_elsewhere: false,
        });
    }
    Ok(agents)
}

/// The first shell word that assigns no environment variable.
fn executable_word(command: &str) -> String {
    shell_words::split(command)
        .ok()
        .and_then(|words| {
            words.into_iter().find(|word| {
                !word
                    .split_once('=')
                    .is_some_and(|(key, _)| crate::session::environment::is_valid_env_key(key))
            })
        })
        .unwrap_or_else(|| command.to_string())
}

#[tracing::instrument(target = "cli.agents", skip_all)]
pub fn run(args: AgentsArgs, profile: &str) -> Result<()> {
    if let Some(AgentsCommand::Detect(detect)) = args.command {
        return run_detect(detect);
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string(&agents_json(profile)?).context("serializing the agent list")?
        );
        return Ok(());
    }
    print_agents(profile)
}

fn print_agents(profile: &str) -> Result<()> {
    let config = session_config(profile)?;
    let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config);
    let available_list = available.available_list();
    let colorize = crate::cli::color_enabled();
    let installed_mark = if colorize {
        "\x1b[32m✓\x1b[0m"
    } else {
        "✓"
    };
    let missing_mark = if colorize {
        "\x1b[31m✗\x1b[0m"
    } else {
        "✗"
    };

    println!("Supported AI coding agents:\n");

    for agent in crate::agents::listed_agents() {
        let installed = available_list.iter().any(|s| s == agent.name);
        if installed {
            println!("  {installed_mark} {:<12} installed", agent.name);
        } else {
            println!(
                "  {missing_mark} {:<12} not installed -- {}",
                agent.name, agent.install_hint
            );
        }
        if let Some(notice) = agent.lifecycle_notice() {
            println!("{}", crate::cli::lifecycle_notice_line("      ", &notice));
        }
    }
    let registry = crate::plugin::registry();
    let plugin_agents = crate::plugin::agent_integration::catalog(
        &registry,
        crate::agents::builtin_tool_names(),
        config
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str()),
    );
    for agent in &plugin_agents {
        if available_list
            .iter()
            .any(|installed| installed == agent.tool)
        {
            println!(
                "  {installed_mark} {:<12} installed (plugin: {})",
                agent.tool, agent.plugin
            );
        } else {
            println!(
                "  {missing_mark} {:<12} runtime not installed (plugin: {})",
                agent.tool, agent.plugin
            );
        }
    }

    let mut custom_agents: Vec<_> = config
        .custom_agents
        .iter()
        .filter(|(name, command)| {
            !name.trim().is_empty()
                && !command.trim().is_empty()
                && !crate::agents::listed_agents().any(|agent| agent.name == name.as_str())
        })
        .map(|(name, _)| name.as_str())
        .collect();
    custom_agents.sort_unstable();
    for name in &custom_agents {
        println!("  {installed_mark} {name:<12} installed (custom)");
    }

    let plugin_installed = plugin_agents
        .iter()
        .filter(|agent| {
            available_list
                .iter()
                .any(|installed| installed == agent.tool)
        })
        .count();
    let installed_count = plugin_installed
        + custom_agents.len()
        + crate::agents::listed_agents()
            .filter(|a| available_list.iter().any(|s| s == a.name))
            .count();
    let total_count =
        crate::agents::listed_agents().count() + plugin_agents.len() + custom_agents.len();

    println!("\n{}/{} agents installed.", installed_count, total_count);

    if installed_count == 0 {
        println!("\nInstall at least one agent to get started.");
        if let Some((name, hint)) = crate::agents::labels_for("claude") {
            println!("Recommended: {name}: {hint}");
        }
    }

    Ok(())
}

/// The `[session]` settings of `profile`, or the global ones when it is empty.
fn session_config(profile: &str) -> Result<SessionConfig> {
    // `resolve_config` would read the default profile for an empty name.
    if !profile.is_empty() {
        crate::session::resolve_existing_profile(profile)?;
    }
    let global = match Config::load() {
        Ok(config) => config.session,
        Err(error) => {
            tracing::warn!(target: "session.store", %error, "Failed to load global config, using defaults");
            return Ok(SessionConfig::default());
        }
    };
    if profile.is_empty() {
        return Ok(global);
    }
    let overrides = match load_profile_config(profile) {
        Ok(overrides) => overrides,
        Err(error) => {
            tracing::warn!(target: "session.profile", profile, %error, "Ignoring the profile config");
            eprintln!(
                "warning: The config of profile '{profile}' failed to load; its overrides are ignored. Check the profile config and try again.\n  reason: {error}"
            );
            return Ok(global);
        }
    };
    // Only `session` is carried into the merge: a non-finite float elsewhere in the global
    // config would panic its JSON round trip.
    let base = Config {
        session: global,
        ..Default::default()
    };
    Ok(merge_configs(base, &overrides).session)
}

/// Exits 0 when a rule matched, 1 when none did, 2 when an input could not be used.
#[tracing::instrument(target = "cli.agents", skip_all)]
pub fn run_detect(args: DetectArgs) -> Result<()> {
    match detect(&args) {
        Ok(true) => Ok(()),
        Ok(false) => Err(super::Exit(1).into()),
        Err(e) => {
            eprintln!("Error: {e:#}");
            Err(super::Exit(2).into())
        }
    }
}

fn detect(args: &DetectArgs) -> Result<bool> {
    let read =
        |path: &PathBuf| std::fs::read(path).with_context(|| format!("reading {}", path.display()));
    let source = String::from_utf8(read(&args.manifest)?).context("manifest is not UTF-8")?;
    let pane = String::from_utf8_lossy(&read(&args.pane)?).into_owned();
    let hook = args
        .hook
        .as_ref()
        .map(|path| -> Result<_> {
            let status = crate::hooks::parse_status(&read(path)?)
                .with_context(|| format!("{} holds no hook status", path.display()))?;
            let age = std::fs::metadata(path)?.modified()?.elapsed().ok();
            Ok(crate::tmux::detect::HookObservation { status, age })
        })
        .transpose()?;
    let observation = crate::tmux::detect::Observation::new(&args.osc_title, hook);
    let report = crate::tmux::detect::detect_with_manifest_source(&source, &pane, &observation)?;
    let detection = report.detection;
    let status = detection
        .as_ref()
        .and_then(|d| d.status)
        .map(|status| status.as_str());
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "matched": detection.is_some(),
                "rule": detection.as_ref().map(|d| &d.rule),
                "status": status,
                "visible": detection.as_ref().is_some_and(|d| d.visible),
                "diagnostic": detection.as_ref().and_then(|d| d.diagnostic.as_ref()),
                "mode": report.mode,
            })
        );
    } else if let Some(d) = &detection {
        println!(
            "rule {} -> {}",
            d.rule,
            status.unwrap_or("no status change")
        );
    } else {
        println!("no rule matched");
    }
    if let (false, Some(mode)) = (args.json, &report.mode) {
        println!("mode {mode}");
    }
    Ok(detection.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn a_takeover_without_sign_in_metadata_keeps_the_bundled_onboarding() {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"id = "aoe.opencode"
name = "OpenCode"
version = "0.2.1"
api_version = 75
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "opencode"
command = "opencode"
"#,
        )
        .unwrap();
        let plugin = crate::plugin::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        };
        let _registry = crate::plugin::install_test_registry(vec![plugin]);
        let _app = crate::session::test_support::isolate_app_dir();
        let agents = agents_json("").unwrap();
        let opencode = agents.iter().find(|agent| agent.id == "opencode").unwrap();
        assert_eq!(opencode.sign_in_command, "opencode auth login");
        assert_eq!(opencode.sign_in_argv, ["opencode", "auth", "login"]);
        assert_eq!(
            opencode.credential_paths,
            [
                ".local/share/opencode/auth.json",
                ".config/opencode/auth.json"
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_custom_agent_only_configuration_reaches_the_json_catalog() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|config| {
            config.session.custom_agents.insert(
                "acme".to_string(),
                "PATH=/opt/acme/bin acme-auth login --config \"$HOME/.acme/config.json\""
                    .to_string(),
            );
        })
        .unwrap();
        let agents = agents_json("").unwrap();
        let acme = agents.iter().find(|agent| agent.id == "acme").unwrap();
        assert_eq!(acme.display_name, "acme");
        assert_eq!(acme.executable, "acme-auth");
        assert_eq!(
            acme.sign_in_argv,
            [
                "PATH=/opt/acme/bin",
                "acme-auth",
                "login",
                "--config",
                "$HOME/.acme/config.json"
            ]
        );
        assert!(acme.credential_paths.is_empty());
        assert_eq!(acme.keychain_service, None);
        assert!(!acme.auth_state_may_be_elsewhere);
    }
}
