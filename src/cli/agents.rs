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
    executable: String,
    install_hint: String,
    sign_in_command: String,
    sign_in_argv: Vec<String>,
    credential_paths: Vec<String>,
    keychain_service: Option<String>,
}

fn argv(command: &str) -> Vec<String> {
    shell_words::split(command)
        .ok()
        .filter(|words| !words.is_empty())
        .unwrap_or_else(|| vec![command.to_string()])
}

fn agents_json() -> Vec<AgentJson> {
    let config = crate::session::Config::load_or_warn();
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
        let sign_in = agent
            .sign_in
            .map(|sign_in| sign_in.command.as_str())
            .unwrap_or(agent.command);
        let executable = crate::plugin::agent_integration::command_executable(agent.command)
            .unwrap_or_else(|| {
                agent
                    .command
                    .split([' ', '\t'])
                    .next_back()
                    .unwrap_or(agent.command)
                    .to_string()
            });
        let auth_state = agent
            .sign_in
            .and_then(|sign_in| sign_in.auth_state.as_ref());
        agents.push(AgentJson {
            id: agent.tool.to_string(),
            display_name,
            command: agent.command.to_string(),
            executable,
            install_hint,
            sign_in_command: sign_in.to_string(),
            sign_in_argv: argv(sign_in),
            credential_paths: auth_state
                .map(|state| state.credential_files.clone())
                .unwrap_or_default(),
            keychain_service: auth_state.and_then(|state| state.keychain_service.clone()),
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
    use super::agents_json;

    #[test]
    fn sign_in_metadata_comes_from_agent_declarations() {
        let agents = agents_json();
        let opencode = agents
            .iter()
            .find(|agent| agent.id == "opencode")
            .expect("opencode is listed");
        assert_eq!(opencode.sign_in_argv, vec!["opencode", "auth", "login"]);
        assert!(opencode
            .credential_paths
            .iter()
            .any(|path| path == ".local/share/opencode/auth.json"));

        let omp = agents
            .iter()
            .find(|agent| agent.id == "omp")
            .expect("omp is listed");
        assert_eq!(omp.sign_in_argv, vec!["omp"]);
        assert!(omp.credential_paths.is_empty());
    }
}
