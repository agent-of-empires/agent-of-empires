//! `agent-of-empires agents` command implementation

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};

#[derive(Args)]
pub struct AgentsArgs {
    /// Print supported agents and onboarding metadata as JSON
    #[arg(long)]
    pub json: bool,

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
    install_hint: String,
    sign_in_command: String,
    credential_paths: Vec<String>,
    keychain_service: Option<String>,
}

fn credential_recipe(id: &str, command: &str) -> (Vec<String>, Option<String>, String) {
    match id {
        "claude" => (
            vec![".claude/.credentials.json".to_string()],
            Some("Claude Code-credentials".to_string()),
            "claude".to_string(),
        ),
        "codex" => (
            vec![".codex/auth.json".to_string()],
            None,
            "codex login".to_string(),
        ),
        "opencode" => (
            vec![
                ".local/share/opencode/auth.json".to_string(),
                ".config/opencode/auth.json".to_string(),
            ],
            None,
            "opencode auth login".to_string(),
        ),
        "omp" => (
            vec![
                ".omp/agent/auth.json".to_string(),
                ".omp/auth.json".to_string(),
                ".config/omp/auth.json".to_string(),
            ],
            None,
            "omp".to_string(),
        ),
        "pi" => (
            vec![
                ".pi/agent/auth.json".to_string(),
                ".pi/auth.json".to_string(),
            ],
            None,
            "pi".to_string(),
        ),
        "gemini" => (
            vec![".gemini/oauth_creds.json".to_string()],
            None,
            "gemini".to_string(),
        ),
        _ => (Vec::new(), None, command.to_string()),
    }
}

fn agents_json() -> Vec<AgentJson> {
    let config = crate::session::Config::load_or_warn();
    let mut agents = Vec::new();
    for agent in crate::agents::listed_agents() {
        let (credential_paths, keychain_service, sign_in_command) =
            credential_recipe(agent.name, agent.binary);
        agents.push(AgentJson {
            id: agent.name.to_string(),
            display_name: agent.display_name.to_string(),
            command: agent.binary.to_string(),
            install_hint: agent.install_hint.to_string(),
            sign_in_command,
            credential_paths,
            keychain_service,
        });
    }
    let registry = crate::plugin::registry();
    let plugin_agents = crate::plugin::agent_integration::catalog(
        &registry,
        crate::agents::builtin_tool_names(),
        config
            .session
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
        let (credential_paths, keychain_service, sign_in_command) =
            credential_recipe(agent.tool, agent.command);
        agents.push(AgentJson {
            id: agent.tool.to_string(),
            display_name,
            command: agent.command.to_string(),
            install_hint,
            sign_in_command,
            credential_paths,
            keychain_service,
        });
    }
    agents
}

#[tracing::instrument(target = "cli.agents", skip_all)]
pub fn run(args: AgentsArgs) -> Result<()> {
    if let Some(AgentsCommand::Detect(detect)) = args.command {
        return run_detect(detect);
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string(&agents_json()).context("serializing the agent list")?
        );
        return Ok(());
    }
    print_agents()
}

fn print_agents() -> Result<()> {
    let config = crate::session::Config::load_or_warn();
    let available = crate::tmux::AvailableTools::detect_with_custom_agents(&config.session);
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
            .session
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

    let plugin_installed = plugin_agents
        .iter()
        .filter(|agent| {
            available_list
                .iter()
                .any(|installed| installed == agent.tool)
        })
        .count();
    let installed_count = plugin_installed
        + crate::agents::listed_agents()
            .filter(|a| available_list.iter().any(|s| s == a.name))
            .count();
    let total_count = crate::agents::listed_agents().count() + plugin_agents.len();

    println!("\n{}/{} agents installed.", installed_count, total_count);

    if installed_count == 0 {
        println!("\nInstall at least one agent to get started.");
        if let Some((name, hint)) = crate::agents::labels_for("claude") {
            println!("Recommended: {name}: {hint}");
        }
    }

    Ok(())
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
    use super::credential_recipe;

    #[test]
    fn omp_and_pi_use_their_agent_config_stores() {
        let (omp_paths, _, omp_sign_in) = credential_recipe("omp", "omp");
        assert!(omp_paths.iter().any(|path| path == ".omp/agent/auth.json"));
        assert_eq!(omp_sign_in, "omp");

        let (pi_paths, _, pi_sign_in) = credential_recipe("pi", "pi");
        assert!(pi_paths.iter().any(|path| path == ".pi/agent/auth.json"));
        assert_eq!(pi_sign_in, "pi");
    }

    #[test]
    fn unknown_agents_fall_back_to_their_command() {
        let (paths, keychain, sign_in) = credential_recipe("custom", "custom-cli");
        assert!(paths.is_empty());
        assert!(keychain.is_none());
        assert_eq!(sign_in, "custom-cli");
    }
}
