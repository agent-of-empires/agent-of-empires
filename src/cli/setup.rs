//! `aoe setup`: the default structured-view path, in one non-interactive run.
//!
//! Detection and the decision both come from `crate::acp::quickstart`, which the
//! first-run wizard also uses, so the CLI and the wizard cannot disagree about
//! the default agent. Both describe the machine the Daemon runs on, so a remote
//! Daemon is refused before any local work.

use std::io::IsTerminal;

use anyhow::{bail, Result};
use clap::Args;
use reqwest::Method;

use crate::acp::client::discovery::discover_env;
use crate::acp::quickstart::{self, Detection};

#[derive(Args)]
pub struct SetupArgs {
    /// Never prompt. With `acp.auto_install_adapters` off, the bundled Pi
    /// adapter is installed only with `--install-adapter`; otherwise the
    /// command that installs it is printed.
    #[arg(long)]
    quick: bool,
    /// Consent to installing the bundled `pi-acp` adapter into the data dir
    /// (no global npm install, no sudo).
    #[arg(long)]
    install_adapter: bool,
    /// Default to this agent, which must already be on the machine, instead of
    /// Pi. Reuses the CLI you already have and its login. A rerun without this
    /// flag keeps the default it finds; passing it changes that default.
    #[arg(long, value_name = "AGENT")]
    agent: Option<String>,
}

#[tracing::instrument(target = "cli.setup", skip_all)]
pub async fn run(args: SetupArgs) -> Result<()> {
    refuse_remote_daemon(discover_env().is_some())?;

    let config = crate::session::config::Config::load_or_warn();
    let detection = Detection::detect_env();
    let app_dir = crate::session::get_app_dir().ok();

    if let Some(requested) = &args.agent {
        if requested != quickstart::DEFAULT_AGENT
            && !detection
                .present_agents
                .iter()
                .any(|name| name == requested)
        {
            let present = if detection.present_agents.is_empty() {
                "none detected".to_string()
            } else {
                detection.present_agents.join(", ")
            };
            bail!(
                "`{requested}` is not an installed agent. Detected: {present}. \
                 Run `aoe agents` for the full list, or leave --agent off to use \
                 Pi."
            );
        }
        if !quickstart::agent_allowed(&config.acp, requested) {
            bail!(
                "`{requested}` is not permitted by [acp] allowed_agents on this host. \
                 Permitted: {}. Ask the operator to add it, or pick one of those \
                 with --agent.",
                allowed_agents(&config.acp)
            );
        }
    }

    let adapter_missing = !quickstart::pi_adapter_ready(app_dir.as_deref());
    let install_allowed = default_target(args.agent.as_deref())
        && (args.install_adapter
            || config.acp.auto_install_adapters
            || (!args.quick
                && adapter_missing
                && install_would_apply(&detection, &config.acp, args.agent.as_deref())
                && prompt_install(quickstart::PI_ADAPTER)));

    let mut plan = quickstart::plan(&detection, &config.acp, install_allowed);
    if let Some(requested) = &args.agent {
        plan.default_agent = requested == quickstart::DEFAULT_AGENT;
        plan.agent = requested.clone();
        plan.adapter_ready = !plan.default_agent || !adapter_missing;
        plan.install = (plan.default_agent && adapter_missing && install_allowed)
            .then_some(quickstart::PI_ADAPTER);
        plan.fallback = None;
        plan.not_allowed = false;
    }
    if !quickstart::agent_allowed(&config.acp, &plan.agent) {
        bail!(
            "`{agent}` is not permitted by [acp] allowed_agents on this host, so \
             there is no default to set. Permitted: {}. Install one of them, or \
             ask the operator to allow {agent}.",
            allowed_agents(&config.acp),
            agent = plan.agent
        );
    }

    println!("aoe setup");
    println!("=========");
    println!("Default agent: {}", plan.agent);
    if let Some(reason) = plan.fallback {
        println!("Using it because {reason}.");
    }
    if args.install_adapter && !plan.default_agent {
        println!(
            "Not installing the bundled {} adapter: the default is {}.",
            quickstart::PI_ADAPTER,
            plan.agent
        );
    }

    let mut adapter_ready = plan.adapter_ready;
    let mut install_failed = false;
    if let (Some(binary), Some(app_dir)) = (plan.install, app_dir.as_deref()) {
        let installed = crate::cli::acp::install_adapters(
            app_dir,
            &[crate::acp::adapters::AdapterRef::Core(binary)],
        )
        .await;
        adapter_ready = installed && quickstart::pi_adapter_ready(Some(app_dir));
        install_failed = !adapter_ready;
    }

    let body = serde_json::json!({
        "agent": plan.agent,
        "explicit": args.agent.is_some(),
    });
    let (applied, write_error) =
        match super::runtime_write(Method::POST, "/api/acp/quickstart", Some(body)).await {
            Ok(value) => match serde_json::from_value::<quickstart::Applied>(value) {
                Ok(applied) => (applied, None),
                Err(e) => (quickstart::Applied::default(), Some(anyhow::Error::from(e))),
            },
            Err(e) => (quickstart::Applied::default(), Some(e)),
        };
    let write_error = write_error.inspect(|e| println!("Could not write the configuration: {e}"));
    if write_error.is_none() {
        let written = undo_lines(&applied);
        if written.is_empty() {
            println!("Configuration already set; nothing to change.");
        } else {
            println!();
            println!("Configured in {}:", crate::session::config_path_display());
            for (key, value, undo) in &written {
                println!("  {key} = \"{value}\"");
                println!("{}", undo_instruction(key, undo));
            }
        }
    }

    if plan.default_agent && !adapter_ready {
        println!();
        println!(
            "The bundled {} adapter cannot start yet. Install or repair it with:\n  {}",
            quickstart::PI_ADAPTER,
            crate::acp::adapters::AdapterRef::Core(quickstart::PI_ADAPTER).install_command()
        );
    }
    if plan.default_agent && !detection.pi_installed {
        println!();
        println!("Pi is not installed yet. Install it with:");
        println!("  npm install -g @earendil-works/pi-coding-agent");
    }
    if plan.default_agent && !pi_plugin_active() {
        println!();
        println!("Install the Pi companion plugin for pane detection and extension setup:");
        println!("  aoe plugin install gh:agent-of-empires/plugin-pi");
    }

    println!();
    if plan.default_agent && !adapter_ready {
        println!("Once the adapter is installed:");
    } else {
        println!("Start a structured session:");
    }
    println!("  aoe add . --agent {} --structured-view", plan.agent);

    if !plan.alternatives.is_empty() {
        println!();
        println!(
            "Already on this machine: {}. Default to one instead with:\n  \
             aoe setup --agent <name>",
            plan.alternatives.join(", ")
        );
    }

    let install_error = install_failed.then(|| {
        anyhow::anyhow!(
            "the bundled {} adapter could not be installed; run `{}` and re-run setup",
            quickstart::PI_ADAPTER,
            crate::acp::adapters::AdapterRef::Core(quickstart::PI_ADAPTER).install_command()
        )
    });
    match (write_error, install_error) {
        (Some(e), Some(install)) => Err(e.context(install.to_string())),
        (Some(e), None) => Err(e),
        (None, Some(install)) => Err(install),
        (None, None) => Ok(()),
    }
}

/// Whether the featured Pi plugin is installed and enabled.
fn pi_plugin_active() -> bool {
    crate::plugin::registry()
        .get("agent-of-empires.pi")
        .is_some_and(|plugin| plugin.enabled)
}

/// The permitted agent keys, for a refusal message.
fn allowed_agents(config: &crate::session::config::AcpConfig) -> String {
    if config.allowed_agents.is_empty() {
        "none".to_string()
    } else {
        config.allowed_agents.join(", ")
    }
}

/// Setup configures one machine: the one whose Daemon launches the agent.
fn refuse_remote_daemon(remote: bool) -> Result<()> {
    if remote {
        bail!(
            "`aoe setup` configures the machine its Daemon runs on, and \
             AOE_DAEMON_URL points at another one. Run `aoe setup` on that \
             host, or unset AOE_DAEMON_URL to configure this one."
        );
    }
    Ok(())
}

/// Whether this run can end up on Pi, and so whether an install is worth
/// asking about.
fn default_target(requested: Option<&str>) -> bool {
    requested.is_none_or(|agent| agent == quickstart::DEFAULT_AGENT)
}

/// Whether installing would change the plan.
fn install_would_apply(
    detection: &Detection,
    config: &crate::session::config::AcpConfig,
    requested: Option<&str>,
) -> bool {
    match requested {
        Some(agent) => agent == quickstart::DEFAULT_AGENT,
        None => {
            let plan = quickstart::plan(detection, config, true);
            plan.default_agent && !plan.not_allowed
        }
    }
}

/// Ask before an install. A non-tty caller (CI, a piped run) never installs
/// silently, so the answer defaults to no.
fn prompt_install(binary: &str) -> bool {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return false;
    }
    print!(
        "Install the bundled {binary} adapter into the aoe data dir \
         (no global npm install)? [y/N] "
    );
    use std::io::Write;
    if std::io::stdout().flush().is_err() {
        return false;
    }
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// How a printed undo restores one written key.
enum Undo {
    Value(String),
    Remove,
}

/// The keys an applied write changed, with the value and how to undo it.
fn undo_lines(applied: &quickstart::Applied) -> Vec<(&'static str, String, Undo)> {
    let mut written = Vec::new();
    if let Some(agent) = &applied.default_agent {
        written.push((
            "acp.default_agent",
            agent.clone(),
            match applied.previous_default_agent.as_deref().map(str::trim) {
                Some(previous) if !previous.is_empty() => Undo::Value(previous.to_string()),
                _ => Undo::Remove,
            },
        ));
    }
    if applied.structured_view {
        written.push((
            "acp.structured_view",
            "structured".to_string(),
            Undo::Value("auto".to_string()),
        ));
    }
    written
}

/// The printed line that undoes one written key.
fn undo_instruction(key: &str, undo: &Undo) -> String {
    match undo {
        Undo::Value(previous) => format!("    undo: set {key} = \"{previous}\" in that file"),
        Undo::Remove => format!("    undo: remove {key} from that file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_daemon_is_refused() {
        assert!(refuse_remote_daemon(false).is_ok());
        let error = refuse_remote_daemon(true)
            .expect_err("a remote Daemon is not the machine setup configures")
            .to_string();
        assert!(error.contains("AOE_DAEMON_URL"), "{error}");
        assert!(error.contains("on that host"), "{error}");
    }
}
