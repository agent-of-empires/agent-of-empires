//! The default structured-view setup: what the machine has, what to configure,
//! and what the bundled agent needs to answer a turn.
//!
//! `aoe setup` and the first-run wizard both plan through [`plan`], so a new
//! surface cannot invent a different default. Detection reads the same ACP
//! registry `aoe acp doctor` reports, never a second agent list.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::acp::agent_registry::AgentRegistry;
use crate::acp::install_hints::AOE_AGENT_BINARY;
use crate::session::config::{AcpAgentDefaults, AcpConfig, StructuredView};

/// The agent AoE bundles, and the quickstart's default.
pub const BUNDLED_AGENT: &str = AOE_AGENT_BINARY;

pub const OTARI_SIGNUP_URL: &str = "https://otari.ai/dashboard/#/signup";
pub const OTARI_QUICKSTART_URL: &str = "https://docs.otari.ai/getting-started/quickstart";
pub const OTARI_SUPPORT_URL: &str = "https://discord.gg/4gf3zXrQUc";

/// An `AOE_AGENT_MODEL` value that routes the bundled agent through Otari.
pub const OTARI_MODEL_EXAMPLE: &str = "openai-compatible:anthropic/claude-fable-5";

/// The legacy name of `claude` in the ACP registry. It is offered by its own
/// name, so it only takes the default when nothing else is permitted.
const CLAUDE_CODE_ALIAS: &str = "claude-code";

/// The bundled agent cannot start a turn here (missing, or its Node is too old)
/// and no install is permitted, so a detected agent takes the default.
const FALLBACK_NO_BUNDLE: &str =
    "the bundled aoe-agent is not ready to run a turn here and installing it was not requested";

/// What this machine has, as `aoe agents` and `aoe acp doctor` see it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detection {
    /// Registry agents whose command resolves, in registry order. Includes the
    /// bundled agent once its adapter is installed.
    pub present_agents: Vec<String>,
    /// The bundled `aoe-agent` adapter is installed and current.
    pub bundled_installed: bool,
    /// The provider credential already in the environment, which decides the
    /// bundled agent's model.
    pub gateway_credential: Option<GatewayCredential>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayCredential {
    /// `OTARI_API_KEY`.
    Otari,
    /// `OPENAI_API_KEY` plus `OPENAI_BASE_URL`: a gateway the user already has.
    Gateway,
    /// `ANTHROPIC_API_KEY` and no gateway, which the adapter's Anthropic default
    /// model already authenticates.
    Anthropic,
}

impl Detection {
    /// Read the host as the doctor does. `app_dir` is only used for the bundled
    /// adapter's install state.
    pub fn detect(app_dir: Option<&Path>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let registry = AgentRegistry::with_defaults();
        let mut present_agents: Vec<String> = registry
            .list()
            .into_iter()
            .filter(|(_, spec)| crate::cli::acp::command_present(&spec.command))
            .map(|(name, _)| name.clone())
            .collect();
        present_agents.sort();
        let gateway_credential = GatewayCredential::from_env(env);
        let bundled_installed = app_dir
            .is_some_and(|app_dir| crate::acp::adapters::runtime_is_ready(app_dir, BUNDLED_AGENT));
        Self {
            present_agents,
            bundled_installed,
            gateway_credential,
        }
    }

    /// [`Detection::detect`] against the real environment and app dir.
    pub fn detect_env() -> Self {
        let app_dir = crate::session::get_app_dir().ok();
        Self::detect(app_dir.as_deref(), &|name| std::env::var(name).ok())
    }
}

impl GatewayCredential {
    /// The credential `env` carries, if any, a gateway first.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        if non_empty(env, "OTARI_API_KEY") {
            Some(Self::Otari)
        } else if non_empty(env, "OPENAI_API_KEY") && non_empty(env, "OPENAI_BASE_URL") {
            Some(Self::Gateway)
        } else if non_empty(env, "ANTHROPIC_API_KEY") {
            Some(Self::Anthropic)
        } else {
            None
        }
    }
}

fn non_empty(env: &dyn Fn(&str) -> Option<String>, name: &str) -> bool {
    env(name).is_some_and(|value| !value.trim().is_empty())
}

/// Whether the bundled agent can start a turn here, by the rule launch applies:
/// the adapter is installed and its Node runtime can run the sources.
pub fn bundled_ready(app_dir: Option<&Path>) -> bool {
    if let Some(dir) = crate::acp::adapters::prebuilt_dir() {
        return dir.join(BUNDLED_AGENT).is_file();
    }
    app_dir.is_some_and(|app_dir| crate::acp::adapters::runtime_is_ready(app_dir, BUNDLED_AGENT))
}

/// How long a request path reuses [`bundled_ready`]'s answer, which may run Node.
const BUNDLED_READY_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// [`bundled_ready`] for the app dir, remembered for 30 seconds so each agent list
/// or setup read doesn't probe Node again.
pub fn bundled_ready_cached() -> bool {
    use std::sync::Mutex;
    use std::time::Instant;
    static MEMO: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let fresh = MEMO
        .lock()
        .ok()
        .and_then(|memo| *memo)
        .filter(|(at, _)| at.elapsed() < BUNDLED_READY_TTL)
        .map(|(_, ready)| ready);
    if let Some(ready) = fresh {
        return ready;
    }
    let ready = bundled_ready(crate::session::get_app_dir().ok().as_deref());
    if let Ok(mut memo) = MEMO.lock() {
        *memo = Some((Instant::now(), ready));
    }
    ready
}

/// Whether a New Session form offers the bundled agent, as the TUI's does: Structured view
/// isn't off for the Profile, the ACP allowlist permits it, no other agent has its name, and
/// `ready` (checked last, since it may run Node) says it can start a turn. It runs only in
/// Structured view.
pub fn bundled_offered(
    config: &crate::session::config::Config,
    policy: &crate::acp::agent_policy::AgentPolicy,
    ready: impl FnOnce() -> bool,
) -> bool {
    config.acp.structured_view != StructuredView::Off
        && policy.allows(BUNDLED_AGENT)
        && !bundled_name_taken(&config.session)
        // A Session start installs it, so it needs no install beforehand.
        && ((config.acp.auto_install_adapters && crate::acp::adapters::prebuilt_dir().is_none())
            || ready())
}

/// A built-in, custom or plugin agent has the bundled agent's name, so the agent list
/// offers that agent in its place.
fn bundled_name_taken(session: &crate::session::config::SessionConfig) -> bool {
    let custom = || {
        session
            .custom_agents
            .iter()
            .filter(|(_, command)| !command.trim().is_empty())
            .map(|(name, _)| name.as_str())
    };
    crate::agents::listed_agents().any(|agent| agent.name == BUNDLED_AGENT)
        || custom().any(|name| name == BUNDLED_AGENT)
        || crate::plugin::agent_integration::catalog(
            &crate::plugin::registry(),
            crate::agents::builtin_tool_names(),
            custom(),
        )
        .iter()
        .any(|agent| agent.tool == BUNDLED_AGENT)
}

/// What the quickstart will do, once detection is folded in with the user's
/// existing configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The agent `acp.default_agent` should name.
    pub agent: String,
    /// The plan's agent is the bundled one.
    pub bundled: bool,
    /// The bundled adapter is installed and current.
    pub bundled_installed: bool,
    /// Bundled adapter to install, when it is missing and allowed.
    pub install: Option<&'static str>,
    /// Agents already on the machine that `[acp] allowed_agents` permits,
    /// offered as the alternative to the bundled default.
    pub alternatives: Vec<String>,
    /// Explain how to get an Otari key: the bundled agent has no credential.
    pub needs_gateway_key: bool,
    /// The gateway credential detection found, which decides the model.
    pub gateway_credential: Option<GatewayCredential>,
    /// Why the bundled agent did not take the default.
    pub fallback: Option<&'static str>,
    /// No agent `[acp] allowed_agents` permits could take the default, so the
    /// plan's agent must not be saved. Only a refusal message is left to give.
    pub not_allowed: bool,
}

impl Plan {
    /// The plan fields a write carries, so a Daemon applies the decision a
    /// Client made on its own host.
    pub fn requested(agent: &str, gateway_credential: Option<GatewayCredential>) -> Self {
        Self {
            agent: agent.to_string(),
            bundled: agent == BUNDLED_AGENT,
            gateway_credential,
            ..Self::default()
        }
    }
}

/// Whether `[acp] allowed_agents` permits `agent` on this machine. The
/// restriction is read from the global config, where the supervisor reads it.
pub fn agent_allowed(config: &AcpConfig, agent: &str) -> bool {
    !config.restrict_agents || config.allowed_agents.iter().any(|allowed| allowed == agent)
}

/// Decide the default from detection plus the current config. An existing
/// value the user saved wins over everything: the quickstart never overwrites
/// it. An absent `acp.default_agent` is the built-in default, which the plan
/// may replace.
pub fn plan(detection: &Detection, config: &AcpConfig, install_allowed: bool) -> Plan {
    // An agent the operator does not permit is never suggested: the supervisor
    // would refuse the saved default at launch. `claude-code` is the legacy name
    // of `claude`, which is offered on its own name here; it only falls back in
    // when `[acp] allowed_agents` permits nothing else, so a machine whose only
    // permitted agent is the alias still gets a default instead of a refusal.
    let permitted = |name: &&String| agent_allowed(config, name);
    let mut alternatives: Vec<String> = detection
        .present_agents
        .iter()
        .filter(|name| name.as_str() != BUNDLED_AGENT && name.as_str() != CLAUDE_CODE_ALIAS)
        .filter(permitted)
        .cloned()
        .collect();
    if alternatives.is_empty() {
        alternatives = detection
            .present_agents
            .iter()
            .filter(|name| name.as_str() == CLAUDE_CODE_ALIAS)
            .filter(permitted)
            .cloned()
            .collect();
    }

    let (agent, bundled, fallback, not_allowed) = match configured_agent(config) {
        // A saved default the operator forbids is still named, so a refusal can
        // report it, but nothing may be written or installed from this plan: the
        // supervisor would refuse the saved default at launch.
        Some(existing) if !agent_allowed(config, existing) => {
            (existing.to_string(), existing == BUNDLED_AGENT, None, true)
        }
        Some(existing) => {
            let bundled = existing == BUNDLED_AGENT;
            (existing.to_string(), bundled, None, false)
        }
        None if agent_allowed(config, BUNDLED_AGENT)
            && (detection.bundled_installed || install_allowed) =>
        {
            (BUNDLED_AGENT.to_string(), true, None, false)
        }
        None if !agent_allowed(config, BUNDLED_AGENT) => match alternatives.first() {
            Some(first) => (first.clone(), false, Some(FALLBACK_NO_BUNDLE), false),
            // Nothing permitted is present: name the bundled agent for the
            // caller's message, but nothing may be written from this plan.
            None => (BUNDLED_AGENT.to_string(), true, None, true),
        },
        None => match alternatives.first() {
            Some(first) => (first.clone(), false, Some(FALLBACK_NO_BUNDLE), false),
            // Nothing is present and nothing may be installed: still name the
            // bundled default, so the doctor command the caller prints applies.
            None => (
                BUNDLED_AGENT.to_string(),
                true,
                Some(FALLBACK_NO_BUNDLE),
                false,
            ),
        },
    };

    let install =
        (agent == BUNDLED_AGENT && !detection.bundled_installed && install_allowed && !not_allowed)
            .then_some(BUNDLED_AGENT);

    Plan {
        agent,
        bundled,
        bundled_installed: detection.bundled_installed,
        install,
        alternatives,
        needs_gateway_key: detection.gateway_credential.is_none(),
        gateway_credential: detection.gateway_credential,
        fallback,
        not_allowed,
    }
}

/// The saved `acp.default_agent`, when the user set one. A blank value counts
/// as unset, since a hand edit can leave one behind.
fn configured_agent(config: &AcpConfig) -> Option<&str> {
    config
        .default_agent
        .as_deref()
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
}

/// The model the bundled agent has to run on here, given a detected credential.
/// The adapter's default is an Anthropic id, so only an `ANTHROPIC_API_KEY` or the
/// user's own `OPENAI_BASE_URL` gateway can run without one. An Otari key, or a key
/// yet to be exported, needs an Otari model.
pub fn bundled_gateway_model(credential: Option<GatewayCredential>) -> Option<&'static str> {
    matches!(credential, None | Some(GatewayCredential::Otari)).then_some(OTARI_MODEL_EXAMPLE)
}

/// The model `aoe setup` and the bundled agent's first Structured launch save for
/// it, given its current defaults: [`bundled_gateway_model`], while no model is set.
/// A `pin_model` with no model stays inert, since a saved model would turn it on.
pub fn bundled_model_to_save(
    defaults: Option<&AcpAgentDefaults>,
    credential: Option<GatewayCredential>,
) -> Option<&'static str> {
    defaults
        .is_none_or(|defaults| defaults.model().is_none() && !defaults.pin_model)
        .then(|| bundled_gateway_model(credential))
        .flatten()
}

/// [`bundled_model_to_save`] for a Structured launch of `agent`.
pub fn launch_gateway_model(
    agent: &str,
    config: &AcpConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    (agent == BUNDLED_AGENT)
        .then(|| {
            bundled_model_to_save(
                config.acp_defaults_for(agent),
                GatewayCredential::from_env(env),
            )
        })
        .flatten()
}

/// The settings a plan has to write, given what the config already says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// `acp.default_agent`, while nothing is saved there.
    pub default_agent: Option<String>,
    /// `acp.structured_view`, when it is still `auto`.
    pub structured_view: bool,
    /// `acp.acp_defaults.<bundled>.model`, while it has no model.
    pub model: Option<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.default_agent.is_none() && !self.structured_view && self.model.is_none()
    }
}

/// Settings to write for `plan`. Only a setting with no stored value is
/// written, so a saved value and a concurrent write are both left alone.
/// `explicit` is an `--agent` request, which replaces whatever is saved: that is
/// the user asking for this default, not a plan guessing at one.
pub fn changes(config: &AcpConfig, plan: &Plan, explicit: bool) -> Changes {
    let configured = configured_agent(config);
    let still_default = configured.is_none();
    // A refusal carries no writable default, whatever the caller asked for.
    let writable_default = !plan.not_allowed && agent_allowed(config, &plan.agent);
    Changes {
        default_agent: (writable_default
            && (still_default || explicit)
            && configured != Some(plan.agent.as_str()))
        .then(|| plan.agent.clone()),
        structured_view: config.structured_view == StructuredView::Auto,
        model: plan
            .bundled
            .then(|| {
                bundled_model_to_save(
                    config.acp_defaults_for(BUNDLED_AGENT),
                    plan.gateway_credential,
                )
            })
            .flatten()
            .map(str::to_string),
    }
}

/// What a quickstart write applied, with the values a caller can offer as undo.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    /// `acp.default_agent`, when it was written.
    pub default_agent: Option<String>,
    /// The value it replaced, or `None` when the key was absent.
    pub previous_default_agent: Option<String>,
    /// `acp.structured_view` moved from `auto` to `structured`.
    pub structured_view: bool,
    /// `acp.acp_defaults.<bundled>.model`, when it was written.
    pub model: Option<String>,
    /// The model the bundled agent runs with once this write landed, whether it
    /// was set here or was already configured. A caller printing a session
    /// command reads this instead of the config it read before the write, which
    /// a concurrent change would make stale.
    #[serde(default)]
    pub effective_model: Option<String>,
}

impl Applied {
    pub fn is_empty(&self) -> bool {
        self.default_agent.is_none() && !self.structured_view && self.model.is_none()
    }
}

/// Write [`changes`] into `config`. The Daemon owns this write, so a remote
/// Client and the config the Daemon reads cannot disagree.
pub fn apply(config: &mut AcpConfig, plan: &Plan, explicit: bool) -> Applied {
    let changes = changes(config, plan, explicit);
    let mut applied = Applied::default();
    if let Some(agent) = changes.default_agent {
        applied.previous_default_agent = config.default_agent.take();
        config.default_agent = Some(agent.clone());
        applied.default_agent = Some(agent);
    }
    if changes.structured_view {
        config.structured_view = StructuredView::Structured;
        applied.structured_view = true;
    }
    if let Some(model) = changes.model {
        config
            .acp_defaults
            .entry(BUNDLED_AGENT.to_string())
            .or_default()
            .model = Some(model.clone());
        applied.model = Some(model);
    }
    applied.effective_model = config
        .acp_defaults
        .get(BUNDLED_AGENT)
        .and_then(|defaults| defaults.model.clone())
        .filter(|model| !model.trim().is_empty());
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::DEFAULT_ACP_AGENT;

    /// `aoe setup` and the first Structured launch save the bundled agent's model by
    /// one rule, so each case checks both.
    #[test]
    fn setup_and_a_launch_save_a_gateway_model_only_for_the_bundled_agent_without_one() {
        const OTARI: &[&str] = &["OTARI_API_KEY"];
        const GATEWAY: &[&str] = &["OPENAI_API_KEY", "OPENAI_BASE_URL"];
        const ANTHROPIC: &[&str] = &["ANTHROPIC_API_KEY"];
        for (agent, model, pin, env, saved) in [
            (BUNDLED_AGENT, None, false, OTARI, Some(OTARI_MODEL_EXAMPLE)),
            (
                BUNDLED_AGENT,
                None,
                false,
                &[][..],
                Some(OTARI_MODEL_EXAMPLE),
            ),
            (
                BUNDLED_AGENT,
                Some(" "),
                false,
                OTARI,
                Some(OTARI_MODEL_EXAMPLE),
            ),
            (BUNDLED_AGENT, Some("mine"), false, OTARI, None),
            (BUNDLED_AGENT, None, false, GATEWAY, None),
            (BUNDLED_AGENT, None, false, ANTHROPIC, None),
            (
                BUNDLED_AGENT,
                None,
                false,
                &["ANTHROPIC_API_KEY", "OTARI_API_KEY"][..],
                Some(OTARI_MODEL_EXAMPLE),
            ),
            (BUNDLED_AGENT, None, true, OTARI, None),
            ("claude", None, false, OTARI, None),
        ] {
            let mut config = AcpConfig::default();
            let defaults = config.acp_defaults.entry(agent.to_string()).or_default();
            defaults.model = model.map(str::to_string);
            defaults.pin_model = pin;
            let lookup = |name: &str| env.contains(&name).then(|| "set".to_string());
            assert_eq!(
                launch_gateway_model(agent, &config, &lookup),
                saved,
                "launch: {agent} {model:?} pin={pin} {env:?}"
            );
            let setup = Plan::requested(agent, GatewayCredential::from_env(&lookup));
            assert_eq!(
                changes(&config, &setup, false).model.as_deref(),
                saved,
                "setup: {agent} {model:?} pin={pin} {env:?}"
            );
        }
    }

    fn detection(present: &[&str], bundled_installed: bool, credential: bool) -> Detection {
        Detection {
            present_agents: present.iter().map(|s| s.to_string()).collect(),
            bundled_installed,
            gateway_credential: credential.then_some(GatewayCredential::Otari),
        }
    }

    fn config(default_agent: Option<&str>, structured_view: StructuredView) -> AcpConfig {
        AcpConfig {
            default_agent: default_agent.map(str::to_string),
            structured_view,
            ..AcpConfig::default()
        }
    }

    #[test]
    fn the_bundled_agent_is_the_default_in_every_unconfigured_case() {
        let cases: [(&str, Detection, bool); 3] = [
            (
                "fresh machine, install allowed",
                detection(&[], false, false),
                true,
            ),
            (
                "bundled adapter already installed",
                detection(&["aoe-agent", "claude"], true, true),
                false,
            ),
            (
                "other agents present, install still allowed",
                detection(&["claude", "codex"], false, false),
                true,
            ),
        ];
        for (name, detection, install_allowed) in cases {
            let config = config(None, StructuredView::Auto);
            let plan = plan(&detection, &config, install_allowed);
            assert_eq!(plan.agent, BUNDLED_AGENT, "{name}");
            assert!(plan.bundled, "{name}");
            assert_eq!(plan.fallback, None, "{name}");
            assert_eq!(
                plan.install,
                (!detection.bundled_installed && install_allowed).then_some(BUNDLED_AGENT),
                "{name}"
            );
            // The bundled agent is offered alongside, never as an alternative.
            assert!(
                !plan.alternatives.iter().any(|a| a == BUNDLED_AGENT),
                "{name}"
            );
        }
    }

    #[test]
    fn a_detected_agent_wins_only_when_the_bundled_one_cannot_run() {
        let config = config(None, StructuredView::Auto);

        let fallback = plan(
            &detection(&["claude", "codex"], false, true),
            &config,
            false,
        );
        assert_eq!(fallback.agent, "claude");
        assert!(!fallback.bundled);
        assert_eq!(fallback.install, None);
        assert_eq!(fallback.fallback, Some(FALLBACK_NO_BUNDLE));
        assert_eq!(fallback.alternatives, vec!["claude", "codex"]);

        // Nothing present and nothing installable: still name the bundled one,
        // so the doctor command printed with it is the fix.
        let nothing = plan(&detection(&[], false, true), &config, false);
        assert_eq!(nothing.agent, BUNDLED_AGENT);
        assert!(nothing.bundled);
        assert_eq!(nothing.install, None);
    }

    #[test]
    fn an_existing_default_is_never_overwritten() {
        // The built-in default counts when it is saved: a stored value is a
        // choice, and only an absent one is the compiled default.
        let cases = ["codex", "claude", BUNDLED_AGENT, DEFAULT_ACP_AGENT];
        for existing in cases {
            let config = config(Some(existing), StructuredView::Auto);
            let detection = detection(&["aoe-agent", "claude", "codex"], true, true);
            let plan = plan(&detection, &config, true);
            assert_eq!(plan.agent, existing);
            assert_eq!(plan.bundled, existing == BUNDLED_AGENT);
            assert_eq!(
                changes(&config, &plan, false).default_agent,
                None,
                "{existing}"
            );
            // A detected agent that is chosen is never installed over.
            assert_eq!(plan.install, None, "{existing}");
        }
    }

    #[test]
    fn writes_happen_only_where_the_config_is_still_default() {
        let plan = plan(
            &detection(&[], false, false),
            &config(None, StructuredView::Auto),
            true,
        );

        let fresh = changes(&config(None, StructuredView::Auto), &plan, false);
        assert_eq!(fresh.default_agent.as_deref(), Some(BUNDLED_AGENT));
        assert!(fresh.structured_view);
        assert!(!fresh.is_empty());

        // Second run: the same write leaves nothing to change.
        let mut settled = config(None, StructuredView::Auto);
        apply(&mut settled, &plan, false);
        assert!(changes(&settled, &plan, false).is_empty());

        // The user's view choice is theirs, whatever it is.
        for view in [
            StructuredView::Terminal,
            StructuredView::Off,
            StructuredView::Structured,
        ] {
            let chosen = config(Some(DEFAULT_ACP_AGENT), view);
            assert!(!changes(&chosen, &plan, false).structured_view, "{view:?}");
        }
    }

    #[test]
    fn an_allowlist_decides_which_defaults_are_suggested() {
        let restricted = |allowed: &[&str]| AcpConfig {
            restrict_agents: true,
            allowed_agents: allowed.iter().map(|a| a.to_string()).collect(),
            ..AcpConfig::default()
        };

        // The bundled agent is ready, but only another agent is permitted: the
        // saved default has to name the permitted one.
        let detection = detection(&["aoe-agent", "claude", "codex"], true, true);
        let permitted = plan(&detection, &restricted(&["codex"]), true);
        assert_eq!(permitted.agent, "codex");
        assert!(!permitted.bundled);
        assert_eq!(permitted.install, None);
        assert_eq!(permitted.alternatives, vec!["codex"]);
        assert!(!permitted.not_allowed);

        // Nothing permitted is present: refuse rather than save a default the
        // supervisor would reject, and offer no install either.
        let nothing = plan(&detection, &restricted(&[]), true);
        assert!(nothing.not_allowed);
        assert_eq!(nothing.install, None);
        assert_eq!(
            changes(&restricted(&[]), &nothing, false).default_agent,
            None
        );
        // An explicit request cannot write it either.
        assert_eq!(
            changes(&restricted(&[]), &nothing, true).default_agent,
            None
        );

        // A saved default is the user's choice, so it is named and never
        // rewritten, but a policy that would refuse it at launch cannot be the
        // target either: setup reports the refusal instead of installing or
        // saving around it.
        let forbidden = AcpConfig {
            restrict_agents: true,
            allowed_agents: vec!["claude".to_string()],
            default_agent: Some("codex".to_string()),
            ..AcpConfig::default()
        };
        // `install_allowed` says a missing adapter could be installed: a refused
        // target still installs nothing.
        let saved = plan(&detection, &forbidden, true);
        assert_eq!(saved.agent, "codex");
        assert!(saved.not_allowed);
        assert_eq!(saved.install, None);
        assert_eq!(saved.alternatives, vec!["claude"]);
        assert_eq!(changes(&forbidden, &saved, false).default_agent, None);
        assert_eq!(changes(&forbidden, &saved, true).default_agent, None);
    }

    /// `claude-code` is the legacy name of `claude`, which is offered on its own
    /// name. A machine whose policy permits only the alias still gets a default
    /// rather than a refusal.
    #[test]
    fn a_sole_permitted_alias_takes_the_default() {
        let restricted = AcpConfig {
            restrict_agents: true,
            allowed_agents: vec![CLAUDE_CODE_ALIAS.to_string()],
            ..AcpConfig::default()
        };
        let both = detection(&["claude", CLAUDE_CODE_ALIAS], false, true);
        let alias = plan(&both, &restricted, false);
        assert_eq!(alias.agent, CLAUDE_CODE_ALIAS);
        assert!(!alias.bundled);
        assert!(!alias.not_allowed);
        assert_eq!(alias.alternatives, vec![CLAUDE_CODE_ALIAS]);

        // The alias does not shadow `claude` when both are permitted.
        let open = AcpConfig::default();
        assert_eq!(plan(&both, &open, false).alternatives, vec!["claude"]);
    }

    #[test]
    fn a_default_written_after_planning_is_not_replaced() {
        let plan = plan(
            &detection(&[], false, false),
            &config(None, StructuredView::Auto),
            true,
        );
        // Another writer set a default while the install ran: the plan is stale.
        let raced = config(Some("codex"), StructuredView::Auto);
        assert_eq!(changes(&raced, &plan, false).default_agent, None);

        // An `--agent` request replaces even a non-default value: that is the
        // user asking for it, and setup reported it as the default.
        assert_eq!(
            changes(&raced, &plan, true).default_agent.as_deref(),
            Some(BUNDLED_AGENT)
        );
    }

    #[test]
    fn the_model_follows_the_detected_credential() {
        let configured = config(None, StructuredView::Auto);
        let otari = plan(&detection(&[], true, true), &configured, false);
        // Without this the adapter's own default is an Anthropic id, which the
        // Otari key cannot authenticate.
        assert_eq!(
            changes(&configured, &otari, false).model.as_deref(),
            Some(OTARI_MODEL_EXAMPLE)
        );

        // A model already set for the bundled agent is kept.
        let mut pinned = config(None, StructuredView::Auto);
        pinned.acp_defaults.insert(
            BUNDLED_AGENT.to_string(),
            crate::session::config::AcpAgentDefaults {
                model: Some("openai-compatible:moonshotai/kimi-k3.1-pro".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(changes(&pinned, &otari, false).model, None);

        // A detected OpenAI-compatible gateway has its own model ids.
        let gateway = Detection {
            gateway_credential: Some(GatewayCredential::Gateway),
            bundled_installed: true,
            ..Detection::default()
        };
        let gateway_plan = plan(&gateway, &configured, false);
        assert_eq!(changes(&configured, &gateway_plan, false).model, None);

        // No credential yet: the model is still written, so a key exported
        // after onboarding reaches an Otari model rather than the adapter's
        // Anthropic default, which that key cannot authenticate either.
        let credentialless = plan(&detection(&[], true, false), &configured, true);
        assert_eq!(
            changes(&configured, &credentialless, false)
                .model
                .as_deref(),
            Some(OTARI_MODEL_EXAMPLE)
        );
    }

    #[test]
    fn the_otari_guidance_tracks_the_gateway_credential() {
        let config = config(None, StructuredView::Auto);
        assert!(
            plan(&detection(&[], true, false), &config, true).needs_gateway_key,
            "no credential means the account guidance applies"
        );
        assert!(!plan(&detection(&[], true, true), &config, true).needs_gateway_key);
        // An Anthropic key runs the adapter's default, so no Otari account is needed,
        // but any gateway credential beside it takes precedence.
        let anthropic = |extra: &'static str| {
            move |name: &str| {
                (name == "ANTHROPIC_API_KEY" || name == extra).then(|| "k".to_string())
            }
        };
        let direct = Detection::detect(None, &anthropic(""));
        assert_eq!(
            direct.gateway_credential,
            Some(GatewayCredential::Anthropic)
        );
        assert!(!plan(&direct, &config, true).needs_gateway_key);
        assert_eq!(
            Detection::detect(None, &anthropic("OTARI_API_KEY")).gateway_credential,
            Some(GatewayCredential::Otari)
        );

        // A gateway credential already in the environment counts too.
        let env = |name: &str| match name {
            "OPENAI_API_KEY" => Some("sk-test".to_string()),
            "OPENAI_BASE_URL" => Some("https://gateway.example/v1".to_string()),
            _ => None,
        };
        assert_eq!(
            Detection::detect(None, &env).gateway_credential,
            Some(GatewayCredential::Gateway)
        );
        let otari_env = |name: &str| (name == "OTARI_API_KEY").then(|| "key".to_string());
        assert_eq!(
            Detection::detect(None, &otari_env).gateway_credential,
            Some(GatewayCredential::Otari)
        );
        // A blank value is not a credential.
        let blank_env = |name: &str| (name == "OTARI_API_KEY").then(|| "  ".to_string());
        assert_eq!(Detection::detect(None, &blank_env).gateway_credential, None);
        // An `OTARI_BASE_URL` with no key beside a complete OpenAI pair is that
        // pair, which is the rule the adapter reads too.
        let mixed_env = |name: &str| match name {
            "OTARI_BASE_URL" => Some("https://otari.example/v1".to_string()),
            "OPENAI_API_KEY" | "OPENAI_BASE_URL" => Some("set".to_string()),
            _ => None,
        };
        assert_eq!(
            Detection::detect(None, &mixed_env).gateway_credential,
            Some(GatewayCredential::Gateway)
        );
    }
}
