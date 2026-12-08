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
use crate::acp::quickstart::{
    self, Detection, GatewayCredential, OTARI_QUICKSTART_URL, OTARI_SIGNUP_URL, OTARI_SUPPORT_URL,
};

#[derive(Args)]
pub struct SetupArgs {
    /// Never prompt. The bundled adapter is installed only with
    /// `--install-adapter` or an `acp.allow_agent_install` already set;
    /// otherwise the command that installs it is printed.
    #[arg(long)]
    quick: bool,
    /// Consent to installing the bundled `aoe-agent` adapter into the data dir
    /// (no global npm install, no sudo).
    #[arg(long)]
    install_adapter: bool,
    /// Default to this agent, which must already be on the machine, instead of
    /// the bundled one. Reuses the CLI you already have and its login. A rerun
    /// without this flag keeps the default it finds; passing it changes that
    /// default.
    #[arg(long, value_name = "AGENT")]
    agent: Option<String>,
}

#[tracing::instrument(target = "cli.setup", skip_all)]
pub async fn run(args: SetupArgs) -> Result<()> {
    // Setup detects this host, installs into this host's data dir and reports
    // what it finds here, while the write lands on the host running the Daemon
    // (ADR 0004). A remote Daemon would make those two disagree.
    refuse_remote_daemon(discover_env().is_some())?;

    let config = crate::session::config::Config::load_or_warn();
    let detection = Detection::detect_env();
    let app_dir = crate::session::get_app_dir().ok();

    // The explicit agent decides whether the bundled adapter matters at all, so
    // it is resolved before any install is offered: `--agent claude` replaces
    // the bundled agent, and a prompt answered here would be discarded below.
    if let Some(requested) = &args.agent {
        if requested != quickstart::BUNDLED_AGENT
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
                 the bundled {agent}.",
                agent = quickstart::BUNDLED_AGENT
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

    // Readiness, not mere installation: a current package whose Node runtime
    // cannot run the sources still needs the install offer, and `--install-adapter
    // --agent aoe-agent` has to reach it.
    let adapter_missing = app_dir
        .as_deref()
        .is_some_and(|app_dir| !quickstart::bundled_ready(Some(app_dir)));
    let install_allowed = bundled_target(args.agent.as_deref())
        && (args.install_adapter
            || config.acp.allow_agent_install
            || (!args.quick
                && adapter_missing
                && install_would_apply(&detection, &config.acp, args.agent.as_deref())
                && prompt_install(quickstart::BUNDLED_AGENT)));

    let mut plan = quickstart::plan(&detection, &config.acp, install_allowed);
    if let Some(requested) = &args.agent {
        plan.bundled = requested == quickstart::BUNDLED_AGENT;
        plan.agent = requested.clone();
        plan.install = (plan.bundled && adapter_missing && install_allowed)
            .then_some(quickstart::BUNDLED_AGENT);
        plan.fallback = None;
        // The automatic plan's refusal is about the agent it chose, not this
        // one; the target is validated once, below.
        plan.not_allowed = false;
    }
    // `[acp] allowed_agents` is the Daemon's rule, and a plan can only judge the
    // agent it picked. The agent this run will actually save is therefore
    // checked once here, before the adapter install or the write: an explicit
    // `--agent` was checked above (which also keeps the install prompt from
    // firing), and an implicit plan arrives with the flag its own choice set.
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
    println!(
        "Default agent: {} {}",
        plan.agent,
        if plan.bundled {
            "(bundled)"
        } else {
            "(already installed)"
        }
    );
    if let Some(reason) = plan.fallback {
        println!("Using it because {reason}.");
    }
    if args.install_adapter && !plan.bundled {
        println!(
            "Not installing the bundled {} adapter: the default is {}.",
            quickstart::BUNDLED_AGENT,
            plan.agent
        );
    }

    let mut adapter_ready = !plan.bundled || detection.bundled_installed;
    let mut install_failed = false;
    if let (Some(binary), Some(app_dir)) = (plan.install, app_dir.as_deref()) {
        let installed = crate::cli::acp::install_adapters(app_dir, &[binary]).await;
        // An install can still leave the runtime short, and the success line
        // has to match what launch would do.
        adapter_ready = installed && quickstart::bundled_ready(Some(app_dir));
        install_failed = !adapter_ready;
    }

    // The Daemon owns the config it reads (ADR 0004), so the write goes through
    // it: a remote Daemon would otherwise report a default it never uses.
    let body = serde_json::json!({
        "agent": plan.agent,
        "explicit": args.agent.is_some(),
        "gateway_credential": plan.gateway_credential,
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
    // Recovery guidance still prints below; a failed write is returned at the
    // end so a script cannot read the run as configured.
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

    if plan.bundled && !adapter_ready {
        println!();
        println!(
            "The bundled adapter cannot start yet. Install or repair it with:\n  \
             aoe acp doctor --fix --adapter {}",
            quickstart::BUNDLED_AGENT
        );
    }

    // Only the bundled agent needs the Otari key; an agent the user already runs
    // keeps its own login.
    let otari = plan.bundled && plan.needs_gateway_key;
    if otari {
        print_otari_guidance();
    }

    println!();
    // The bundled agent's default model routes straight to Anthropic, so its
    // session line pins a gateway model id. Pinning is per session, since the
    // Daemon forwards only allowlisted provider variables, so an exported
    // AOE_AGENT_MODEL would be dropped. The model comes from the Daemon's answer
    // rather than from the config read above: that read predates the write, so it
    // could pin a value the Daemon has since replaced, and it is empty when the
    // write failed.
    let credential = plan
        .bundled
        .then_some(detection.gateway_credential)
        .flatten();
    let session_model = plan
        .bundled
        .then(|| applied.effective_model.clone())
        .flatten();
    let otari_pending = otari && session_model.as_deref() == Some(quickstart::OTARI_MODEL_EXAMPLE);
    if plan.bundled && otari_pending {
        println!("Once the key is exported, start a session on an Otari model:");
    } else if plan.bundled && session_model.is_some() {
        println!("Start a session with the configured model:");
    } else if credential == Some(GatewayCredential::Gateway) {
        println!("Start a session, pinning a model id your gateway serves:");
    } else if credential == Some(GatewayCredential::Anthropic) {
        println!("Start a structured session on the adapter's Anthropic default:");
    } else if plan.bundled {
        println!("Start a session on an Otari model:");
    } else if !adapter_ready {
        println!("Once the adapter is installed:");
    } else {
        println!("Start a structured session:");
    }
    println!(
        "  {}",
        session_command(
            &plan.agent,
            plan.bundled,
            session_model.as_deref(),
            credential
        )
    );

    if !plan.alternatives.is_empty() {
        println!();
        println!(
            "Already on this machine: {}. Default to one instead with:\n  \
             aoe setup --agent <name>",
            plan.alternatives.join(", ")
        );
    }

    // A requested install that failed leaves the default unusable, so the run
    // reports it. A configuration write error is reported first, since it is
    // the setting the caller asked to persist.
    let install_error = install_failed.then(|| {
        anyhow::anyhow!(
            "the bundled {} adapter could not be installed; run `aoe acp doctor --fix \
             --adapter {}` and re-run setup",
            quickstart::BUNDLED_AGENT,
            quickstart::BUNDLED_AGENT
        )
    });
    match (write_error, install_error) {
        (Some(e), Some(install)) => Err(e.context(install.to_string())),
        (Some(e), None) => Err(e),
        (None, Some(install)) => Err(install),
        (None, None) => Ok(()),
    }
}

/// The `aoe add` line setup prints, given the model the first session runs on.
/// `None` means no model was established or preserved, so the bundled agent's
/// line falls back to what its credential needs: a placeholder for the user's own
/// gateway, no model for an Anthropic key, else the Otari example.
fn session_command(
    agent: &str,
    bundled: bool,
    model: Option<&str>,
    credential: Option<GatewayCredential>,
) -> String {
    let model = match (bundled, model, credential) {
        (false, _, _) | (true, None, Some(GatewayCredential::Anthropic)) => {
            return format!("aoe add . --agent {agent} --structured-view");
        }
        (true, Some(model), _) => model.to_string(),
        (true, None, Some(GatewayCredential::Gateway)) => {
            "openai-compatible:<vendor>/<model>".to_string()
        }
        (true, None, _) => quickstart::OTARI_MODEL_EXAMPLE.to_string(),
    };
    format!(
        "aoe add . --agent {agent} --structured-view --model {}",
        shell_word(&model)
    )
}

/// The printed shell word for `value`: single-quoted, so a configured model id
/// reaches `aoe` as one argument even when it contains whitespace, and so the
/// `<vendor>/<model>` placeholder stays a placeholder rather than a redirection.
fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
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
/// Detection, the adapter install and the gateway choice are all read here, so
/// a remote Daemon cannot be told apart from this host and the run stops before
/// any of it, rather than configuring the wrong machine.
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

/// Whether this run can end up on the bundled agent, and so whether an install
/// is worth asking about. `--agent <name>` replaces the bundled agent, and the
/// final plan then drops any install, so the answer must not be collected.
fn bundled_target(requested: Option<&str>) -> bool {
    requested.is_none_or(|agent| agent == quickstart::BUNDLED_AGENT)
}

/// Whether installing would change the plan. An explicit agent decides on its
/// own, because it replaces the plan's choice: `--agent aoe-agent` targets the
/// bundled adapter whatever the saved default says. Without one, a default the
/// user already chose wins over the bundled agent, so an answer to the prompt
/// would be discarded.
fn install_would_apply(
    detection: &Detection,
    config: &crate::session::config::AcpConfig,
    requested: Option<&str>,
) -> bool {
    match requested {
        Some(agent) => agent == quickstart::BUNDLED_AGENT,
        None => {
            let plan = quickstart::plan(detection, config, true);
            // A refused plan installs nothing: the run stops before the write.
            plan.bundled && !plan.not_allowed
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

fn print_otari_guidance() {
    println!();
    println!("Otari account (aoe-agent needs a provider key)");
    println!("  Otari is Mozilla AI's model gateway, and the key is all aoe-agent needs.");
    println!("  1. Create a free account (GitHub, Google or email):");
    println!("       {OTARI_SIGNUP_URL}");
    println!("  2. Create an API key in the dashboard.");
    println!("  3. Export it where the daemon runs. The model is already configured:");
    println!("       export OTARI_API_KEY=\"paste-the-key-here\"");
    println!("  Docs: {OTARI_QUICKSTART_URL}");
    println!("  Support: Mozilla AI Discord {OTARI_SUPPORT_URL}");
}

/// How a printed undo restores one written key.
enum Undo {
    /// Assign the value the key had before.
    Value(String),
    /// Remove the key: a placeholder value is itself a value the next setup
    /// would treat as chosen.
    Remove,
}

/// The keys an applied write changed, with the value and how to undo it.
fn undo_lines(applied: &quickstart::Applied) -> Vec<(&'static str, String, Undo)> {
    let mut written = Vec::new();
    if let Some(agent) = &applied.default_agent {
        // The undo value is whatever was there, so `--agent` over a saved
        // default can be reverted. A blank one is an unset key to remove.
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
    if let Some(model) = &applied.model {
        written.push((
            "acp.acp_defaults.aoe-agent.model",
            model.clone(),
            Undo::Remove,
        ));
    }
    written
}

/// The printed line that undoes one written key.
fn undo_instruction(key: &str, undo: &Undo) -> String {
    match undo {
        Undo::Value(previous) => format!("    undo: set {key} = \"{previous}\" in that file"),
        // Assigning a placeholder would be a model the next setup treats as
        // chosen, so the only undo is removing the key.
        Undo::Remove => format!("    undo: remove {key} from that file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model default's undo has to remove the key: assigning a placeholder
    /// would leave a model the next setup treats as chosen.
    #[test]
    fn the_model_default_undo_removes_the_key() {
        let line = undo_instruction("acp.acp_defaults.aoe-agent.model", &Undo::Remove);
        assert_eq!(
            line,
            "    undo: remove acp.acp_defaults.aoe-agent.model from that file"
        );
        assert!(!line.contains("(unset)"), "{line}");
    }

    /// The printed session line carries the model the config actually holds, so
    /// copying it cannot override a selection setup preserved. The model is one
    /// quoted shell word: a saved value with whitespace no longer splits, and the
    /// `<vendor>/<model>` placeholder is not a redirection.
    #[test]
    fn the_session_line_keeps_the_configured_model() {
        let saved = "openai-compatible:moonshotai/kimi-k3.1-pro";
        assert_eq!(
            session_command(quickstart::BUNDLED_AGENT, true, Some(saved), None),
            format!(
                "aoe add . --agent {} --structured-view --model '{saved}'",
                quickstart::BUNDLED_AGENT
            )
        );
        // Whitespace and an embedded quote survive as a single argument.
        let spaced = "openai-compatible:vendor/a model with 'quotes'";
        assert_eq!(
            session_command(quickstart::BUNDLED_AGENT, true, Some(spaced), None),
            format!(
                "aoe add . --agent {} --structured-view --model \
                 'openai-compatible:vendor/a model with '\\''quotes'\\'''",
                quickstart::BUNDLED_AGENT
            )
        );
        // A gateway the user already runs names a placeholder: its model ids
        // are not the Otari example.
        assert_eq!(
            session_command(
                quickstart::BUNDLED_AGENT,
                true,
                None,
                Some(GatewayCredential::Gateway)
            ),
            format!(
                "aoe add . --agent {} --structured-view \
                 --model 'openai-compatible:<vendor>/<model>'",
                quickstart::BUNDLED_AGENT
            )
        );
        // Nothing established and no own gateway: the Otari example still
        // routes the first turn through the key setup describes.
        assert_eq!(
            session_command(quickstart::BUNDLED_AGENT, true, None, None),
            format!(
                "aoe add . --agent {} --structured-view --model '{}'",
                quickstart::BUNDLED_AGENT,
                quickstart::OTARI_MODEL_EXAMPLE
            )
        );
        // An Anthropic key runs the adapter's default, so no model is named.
        assert_eq!(
            session_command(
                quickstart::BUNDLED_AGENT,
                true,
                None,
                Some(GatewayCredential::Anthropic)
            ),
            format!(
                "aoe add . --agent {} --structured-view",
                quickstart::BUNDLED_AGENT
            )
        );
        assert_eq!(
            session_command("claude", false, None, None),
            "aoe add . --agent claude --structured-view"
        );
    }

    /// Detection and the install are read from the host running this process,
    /// so a remote Daemon has to be refused before either happens.
    #[test]
    fn a_remote_daemon_is_refused() {
        assert!(refuse_remote_daemon(false).is_ok());
        let error = refuse_remote_daemon(true)
            .expect_err("a remote Daemon is not the machine setup configures")
            .to_string();
        assert!(error.contains("AOE_DAEMON_URL"), "{error}");
        assert!(error.contains("on that host"), "{error}");
    }

    /// `--agent claude` replaces the bundled agent, so offering to install the
    /// bundled adapter would only collect an answer the plan discards.
    #[test]
    fn only_the_bundled_agent_offers_an_install() {
        assert!(bundled_target(None));
        assert!(bundled_target(Some(quickstart::BUNDLED_AGENT)));
        assert!(!bundled_target(Some("claude-code")));

        // A saved native default wins in the planner, so the answer would be
        // discarded there too.
        let detection = Detection {
            present_agents: vec!["claude".to_string()],
            bundled_installed: false,
            gateway_credential: Some(GatewayCredential::Otari),
        };
        let native = crate::session::config::AcpConfig {
            default_agent: Some("claude".to_string()),
            ..Default::default()
        };
        // A saved native default: implicit setup keeps it, an explicit native
        // agent keeps it too, and only an explicit bundled agent replaces it.
        assert!(!install_would_apply(&detection, &native, None));
        assert!(!install_would_apply(&detection, &native, Some("claude")));
        assert!(install_would_apply(
            &detection,
            &native,
            Some(quickstart::BUNDLED_AGENT)
        ));
        assert!(install_would_apply(
            &detection,
            &crate::session::config::AcpConfig::default(),
            None
        ));
        assert!(!install_would_apply(
            &detection,
            &crate::session::config::AcpConfig::default(),
            Some("claude")
        ));
        assert_eq!(
            undo_instruction("acp.structured_view", &Undo::Value("auto".into())),
            "    undo: set acp.structured_view = \"auto\" in that file"
        );
    }
}
