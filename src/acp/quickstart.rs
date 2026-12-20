//! The default structured-view setup: what the machine has and what to configure.
//!
//! `aoe setup` and the first-run wizard both plan through [`plan`], so a new
//! surface cannot invent a different default. Detection reads the same ACP
//! registry `aoe acp doctor` reports, never a second agent list.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::acp::agent_registry::AgentRegistry;
use crate::session::config::{AcpConfig, StructuredView};

/// The quickstart's default agent: Pi through the bundled `pi-acp` adapter.
pub const DEFAULT_AGENT: &str = "pi";
/// The bundled adapter `pi` runs through.
pub const PI_ADAPTER: &str = "pi-acp";

/// The legacy name of `claude` in the ACP registry. It is offered by its own
/// name, so it only takes the default when nothing else is permitted.
const CLAUDE_CODE_ALIAS: &str = "claude-code";

/// Pi is not installed and no install is permitted, so a detected agent takes
/// the default.
const FALLBACK_NO_PI: &str = "Pi (`pi`) is not installed on this machine";
/// Pi is excluded by `[acp] allowed_agents`, so a detected agent takes the
/// default.
const FALLBACK_NOT_ALLOWED: &str = "Pi (`pi`) is not permitted by [acp] allowed_agents";

/// What this machine has, as `aoe agents` and `aoe acp doctor` see it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detection {
    /// Registry agents whose command resolves, in registry order.
    pub present_agents: Vec<String>,
    /// The `pi` CLI is on PATH.
    pub pi_installed: bool,
    /// The bundled `pi-acp` adapter is installed and current.
    pub pi_adapter_ready: bool,
}

impl Detection {
    /// Read the host as the doctor does. `app_dir` is only used for the bundled
    /// adapter's install state.
    pub fn detect(app_dir: Option<&Path>, _env: &dyn Fn(&str) -> Option<String>) -> Self {
        let registry = AgentRegistry::with_defaults();
        let mut present_agents: Vec<String> = registry
            .list()
            .into_iter()
            .filter(|(_, spec)| crate::acp::command_lookup::command_present(&spec.command))
            .map(|(name, _)| name.clone())
            .collect();
        present_agents.sort();
        Self {
            present_agents,
            pi_installed: crate::acp::command_lookup::command_present(DEFAULT_AGENT),
            pi_adapter_ready: pi_adapter_ready(app_dir),
        }
    }

    /// [`Detection::detect`] against the real environment and app dir.
    pub fn detect_env() -> Self {
        let app_dir = crate::session::get_app_dir().ok();
        Self::detect(app_dir.as_deref(), &|name| std::env::var(name).ok())
    }
}

/// Whether the bundled `pi-acp` adapter can start a turn here.
pub fn pi_adapter_ready(app_dir: Option<&Path>) -> bool {
    if let Some(dir) = crate::acp::adapters::prebuilt_dir() {
        return dir.join(PI_ADAPTER).is_file();
    }
    app_dir.is_some_and(|app_dir| crate::acp::adapters::runtime_is_ready(app_dir, PI_ADAPTER))
}

/// What the quickstart will do, once detection is folded in with the user's
/// existing configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The agent `acp.default_agent` should name.
    pub agent: String,
    /// Whether the selected agent is the quickstart default (`pi`).
    pub default_agent: bool,
    /// Whether its adapter is installed and current.
    pub adapter_ready: bool,
    /// Bundled adapter to install, when it is missing and allowed.
    pub install: Option<&'static str>,
    /// Agents already on the machine that `[acp] allowed_agents` permits,
    /// offered as the alternative to the default.
    pub alternatives: Vec<String>,
    /// Why the default agent did not take the default.
    pub fallback: Option<&'static str>,
    /// No agent `[acp] allowed_agents` permits could take the default, so the
    /// plan's agent must not be saved. Only a refusal message is left to give.
    pub not_allowed: bool,
}

impl Plan {
    /// The plan fields a write carries, so a Daemon applies the decision a
    /// Client made on its own host.
    pub fn requested(agent: &str) -> Self {
        Self {
            agent: agent.to_string(),
            adapter_ready: agent != DEFAULT_AGENT,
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
    let permitted = |name: &&String| agent_allowed(config, name);
    let mut alternatives: Vec<String> = detection
        .present_agents
        .iter()
        .filter(|name| name.as_str() != DEFAULT_AGENT && name.as_str() != CLAUDE_CODE_ALIAS)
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

    let (agent, default_agent, fallback, not_allowed) = match configured_agent(config) {
        Some(existing) if !agent_allowed(config, existing) => {
            (existing.to_string(), existing == DEFAULT_AGENT, None, true)
        }
        Some(existing) => (existing.to_string(), existing == DEFAULT_AGENT, None, false),
        None if agent_allowed(config, DEFAULT_AGENT)
            && (detection.pi_installed || alternatives.is_empty()) =>
        {
            (DEFAULT_AGENT.to_string(), true, None, false)
        }
        None if !agent_allowed(config, DEFAULT_AGENT) => match alternatives.first() {
            Some(first) => (first.clone(), false, Some(FALLBACK_NOT_ALLOWED), false),
            None => (DEFAULT_AGENT.to_string(), true, None, true),
        },
        None => match alternatives.first() {
            Some(first) => (first.clone(), false, Some(FALLBACK_NO_PI), false),
            None => (DEFAULT_AGENT.to_string(), true, Some(FALLBACK_NO_PI), false),
        },
    };

    let adapter_ready = if agent == DEFAULT_AGENT {
        detection.pi_adapter_ready
    } else {
        true
    };
    let install = (agent == DEFAULT_AGENT
        && default_agent
        && !adapter_ready
        && install_allowed
        && !not_allowed)
        .then_some(PI_ADAPTER);

    Plan {
        agent,
        default_agent,
        adapter_ready,
        install,
        alternatives,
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

/// The settings a plan has to write, given what the config already says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// `acp.default_agent`, while nothing is saved there.
    pub default_agent: Option<String>,
    /// `acp.structured_view`, when it is still `auto`.
    pub structured_view: bool,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.default_agent.is_none() && !self.structured_view
    }
}

/// Settings to write for `plan`. Only a setting with no stored value is
/// written, so a saved value and a concurrent write are both left alone.
/// `explicit` is an `--agent` request, which replaces whatever is saved: that is
/// the user asking for this default, not a plan guessing at one.
pub fn changes(config: &AcpConfig, plan: &Plan, explicit: bool) -> Changes {
    let configured = configured_agent(config);
    let still_default = configured.is_none();
    let writable_default = !plan.not_allowed && agent_allowed(config, &plan.agent);
    Changes {
        default_agent: (writable_default
            && (still_default || explicit)
            && configured != Some(plan.agent.as_str()))
        .then(|| plan.agent.clone()),
        structured_view: config.structured_view == StructuredView::Auto,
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
}

impl Applied {
    pub fn is_empty(&self) -> bool {
        self.default_agent.is_none() && !self.structured_view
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
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::DEFAULT_ACP_AGENT;

    fn detection(present: &[&str], pi_installed: bool, pi_adapter_ready: bool) -> Detection {
        Detection {
            present_agents: present.iter().map(|s| s.to_string()).collect(),
            pi_installed,
            pi_adapter_ready,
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
    fn pi_is_the_default_and_its_adapter_installs_when_missing() {
        for (name, detection, install_allowed, want_install) in [
            (
                "fresh machine, install allowed",
                detection(&[], false, false),
                true,
                true,
            ),
            (
                "pi CLI installed, adapter ready",
                detection(&["pi"], true, true),
                false,
                false,
            ),
            (
                "pi CLI installed, adapter missing",
                detection(&["pi"], true, false),
                true,
                true,
            ),
        ] {
            let plan = plan(
                &detection,
                &config(None, StructuredView::Auto),
                install_allowed,
            );
            assert_eq!(plan.agent, DEFAULT_AGENT, "{name}");
            assert!(plan.default_agent, "{name}");
            assert_eq!(plan.fallback, None, "{name}");
            assert_eq!(plan.install, want_install.then_some(PI_ADAPTER), "{name}");
        }
    }

    #[test]
    fn a_missing_pi_falls_back_to_an_installed_agent() {
        let plan = plan(
            &detection(&["claude", "pi"], false, true),
            &config(None, StructuredView::Auto),
            true,
        );
        assert_eq!(plan.agent, "claude");
        assert!(!plan.default_agent);
        assert_eq!(plan.fallback, Some(FALLBACK_NO_PI));
        assert_eq!(plan.install, None);
    }

    #[test]
    fn an_existing_default_is_never_overwritten() {
        for existing in ["codex", "claude", DEFAULT_AGENT, DEFAULT_ACP_AGENT] {
            let config = config(Some(existing), StructuredView::Auto);
            let detection = detection(&["pi", "claude", "codex"], true, true);
            let plan = plan(&detection, &config, true);
            assert_eq!(plan.agent, existing);
            assert_eq!(plan.default_agent, existing == DEFAULT_AGENT);
            assert_eq!(changes(&config, &plan, false).default_agent, None);
            assert_eq!(plan.install, None);
        }
    }

    #[test]
    fn an_allowlist_decides_which_defaults_are_suggested() {
        let restricted = |allowed: &[&str]| AcpConfig {
            restrict_agents: true,
            allowed_agents: allowed.iter().map(|a| a.to_string()).collect(),
            ..AcpConfig::default()
        };

        let detection = detection(&["pi", "claude", "codex"], true, true);
        let permitted = plan(&detection, &restricted(&["codex"]), true);
        assert_eq!(permitted.agent, "codex");
        assert!(!permitted.default_agent);
        assert_eq!(permitted.install, None);
        assert_eq!(permitted.fallback, Some(FALLBACK_NOT_ALLOWED));
        assert_eq!(permitted.alternatives, vec!["codex"]);

        let nothing = plan(&detection, &restricted(&[]), true);
        assert!(nothing.not_allowed);
        assert_eq!(nothing.install, None);
        assert_eq!(
            changes(&restricted(&[]), &nothing, false).default_agent,
            None
        );
        assert_eq!(
            changes(&restricted(&[]), &nothing, true).default_agent,
            None
        );

        let forbidden = AcpConfig {
            restrict_agents: true,
            allowed_agents: vec!["claude".to_string()],
            default_agent: Some("codex".to_string()),
            ..AcpConfig::default()
        };
        let saved = plan(&detection, &forbidden, true);
        assert_eq!(saved.agent, "codex");
        assert!(saved.not_allowed);
        assert_eq!(saved.install, None);
        assert_eq!(changes(&forbidden, &saved, false).default_agent, None);
        assert_eq!(changes(&forbidden, &saved, true).default_agent, None);
    }

    #[test]
    fn a_default_written_after_planning_is_not_replaced() {
        let plan = plan(
            &detection(&[], false, false),
            &config(None, StructuredView::Auto),
            true,
        );
        let raced = config(Some("codex"), StructuredView::Auto);
        assert_eq!(changes(&raced, &plan, false).default_agent, None);
        assert_eq!(
            changes(&raced, &plan, true).default_agent.as_deref(),
            Some(DEFAULT_AGENT)
        );
    }
}
