//! Pane rules a plugin declares for its agent, compiled once per declaration.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use super::adapter;
use super::manifest::Manifest;
use super::Detector;

/// One declared rule: a status and the single matcher that reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredRule {
    pub status: crate::session::Status,
    pub contains: Option<String>,
    pub regex: Option<String>,
}

/// The declaring plugin and the detector of its rules.
struct DeclaredAgent {
    plugin: String,
    detector: &'static Detector,
}

/// Declarations live for the process, like the compile-time manifests, so each
/// set of rules is compiled and leaked once. `compiled` outlives withdrawal, so
/// a plugin that drops out of one reload and comes back reuses its detector
/// instead of leaking a second one.
#[derive(Default)]
struct Registry {
    agents: HashMap<String, DeclaredAgent>,
    compiled: Vec<((String, Vec<DeclaredRule>), &'static Detector)>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

/// The declared rules currently installed, for tests that restore prior state. Each active
/// detector is the one `compiled` built from exactly those rules, so its pointer names them.
#[cfg(test)]
pub(super) fn snapshot() -> Vec<(String, String, Vec<DeclaredRule>)> {
    let registry = REGISTRY.lock().unwrap_or_else(|error| error.into_inner());
    registry
        .agents
        .iter()
        .filter_map(|(agent, declared)| {
            let ((_, rules), _) = registry.compiled.iter().find(|((name, _), detector)| {
                name == agent && std::ptr::eq(*detector, declared.detector)
            })?;
            Some((agent.clone(), declared.plugin.clone(), rules.clone()))
        })
        .collect()
}

/// Replaces every declared agent's detector, each as `(agent, plugin id, rules)`. An agent
/// left out stops being read from its pane, and one whose rules do not compile keeps no
/// detector.
pub fn install(declarations: Vec<(String, String, Vec<DeclaredRule>)>) {
    let mut registry = REGISTRY.lock().unwrap_or_else(|error| error.into_inner());
    let mut next = HashMap::with_capacity(declarations.len());
    for (agent, plugin, rules) in declarations {
        if rules.is_empty() {
            continue;
        }
        let detector = match registry
            .compiled
            .iter()
            .find(|((compiled_agent, compiled_rules), _)| {
                compiled_agent == &agent && compiled_rules == &rules
            })
            .map(|(_, detector)| *detector)
        {
            Some(detector) => detector,
            None => match compile(&agent, &rules) {
                Ok(detector) => {
                    let detector: &'static Detector = Box::leak(Box::new(detector));
                    registry
                        .compiled
                        .push(((agent.clone(), rules.clone()), detector));
                    detector
                }
                Err(error) => {
                    tracing::warn!(target: "tmux.status",
                        "declared pane rules for {agent} were ignored: {error}");
                    continue;
                }
            },
        };
        next.insert(agent, DeclaredAgent { plugin, detector });
    }
    // A pane polled while its detector was absent kept its old capture key, so a detector
    // that returns unchanged must still force a capture.
    let changed = next.len() != registry.agents.len()
        || next.iter().any(|(agent, declared)| {
            registry
                .agents
                .get(agent)
                .is_none_or(|old| !std::ptr::eq(old.detector, declared.detector))
        });
    registry.agents = next;
    if changed {
        crate::tmux::status_rules::bump_generation();
    }
}

fn compile(agent: &str, rules: &[DeclaredRule]) -> anyhow::Result<Detector> {
    Ok(Detector {
        manifest: Manifest::declared(agent, rules)?,
        adapter: &adapter::PLAIN,
    })
}

pub(super) fn detector(agent: &str) -> Option<&'static Detector> {
    let registry = REGISTRY.lock().unwrap_or_else(|error| error.into_inner());
    registry.agents.get(agent).map(|declared| declared.detector)
}

/// The detector of `agent`'s rules when `plugin` is the one that declared them.
pub(super) fn detector_of(agent: &str, plugin: &str) -> Option<&'static Detector> {
    let registry = REGISTRY.lock().unwrap_or_else(|error| error.into_inner());
    registry
        .agents
        .get(agent)
        .filter(|declared| declared.plugin == plugin)
        .map(|declared| declared.detector)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Status;

    fn contains(status: Status, text: &str) -> DeclaredRule {
        DeclaredRule {
            status,
            contains: Some(text.to_string()),
            regex: None,
        }
    }

    // These tests replace the process-wide registry, so they share the `hook_base` key
    // with the plugin tests that reload it in order to install these rules.
    #[test]
    #[serial_test::serial(hook_base)]
    fn declared_rules_read_the_screen_in_declaration_order() {
        install(vec![(
            "declared-agent".to_string(),
            "test.plugin".to_string(),
            vec![
                contains(Status::Waiting, "proceed?"),
                contains(Status::Running, "working"),
            ],
        )]);
        let declared = detector("declared-agent").expect("declared agent has a detector");
        let detect = |screen: &str| {
            declared
                .detect(screen, &super::super::Observation::new("", None))
                .status
        };
        assert_eq!(detect("Working…\nproceed?"), Some(Status::Waiting));
        assert_eq!(detect("working…"), Some(Status::Running));
        // No rule matches: the pane reads idle, as configured status rules do.
        assert_eq!(detect("nothing here"), Some(Status::Idle));
        assert!(
            !declared.screen_can_read_idle(),
            "no declared rule reports idle from the screen"
        );
        install(Vec::new());
        assert!(detector("declared-agent").is_none());
    }

    /// A declared rule reads the whole capture, unlike a built-in manifest rule's
    /// recent window, so text high in the scrollback still matches.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_declared_rule_reads_beyond_the_recent_window() {
        install(vec![(
            "declared-window".to_string(),
            "test.plugin".to_string(),
            vec![contains(Status::Waiting, "proceed?")],
        )]);
        let declared = detector("declared-window").expect("detector");
        let mut screen = String::from("proceed?\n");
        for line in 0..40 {
            screen.push_str(&format!("log line {line}\n"));
        }
        assert_eq!(
            declared
                .detect(&screen, &super::super::Observation::new("", None))
                .status,
            Some(Status::Waiting)
        );
        install(Vec::new());
    }

    /// A whole-capture match may be scrollback an agent that has exited left
    /// behind, so a declared rule must not claim the agent's live chrome: a
    /// `waiting` rule that did would skip the shell check in `status_update` and
    /// publish Waiting while a live shell owns the pane.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_declared_rule_does_not_claim_the_live_chrome() {
        install(vec![(
            "declared-not-chrome".to_string(),
            "test.plugin".to_string(),
            vec![contains(Status::Waiting, "proceed?")],
        )]);
        let declared = detector("declared-not-chrome").expect("detector");
        let mut screen = String::from("proceed?\n");
        for line in 0..40 {
            screen.push_str(&format!("log line {line}\n"));
        }
        let detection = declared.detect(&screen, &super::super::Observation::new("", None));
        assert_eq!(detection.status, Some(Status::Waiting));
        assert!(
            !detection.visible,
            "scrollback evidence is not the agent's live chrome"
        );
        install(Vec::new());
    }

    /// Cover #7261: a detector that leaves and returns unchanged must move the rules
    /// generation, or a pane polled in between reuses the fallback's verdict.
    #[test]
    #[serial_test::serial(hook_base)]
    fn withdrawing_or_returning_a_detector_moves_the_rules_generation() {
        use crate::tmux::status_rules::generation;
        let rules = || {
            vec![(
                "declared-gen".to_string(),
                "plugin".to_string(),
                vec![contains(Status::Running, "working")],
            )]
        };
        install(rules());
        let enabled = generation();
        install(rules());
        assert_eq!(
            generation(),
            enabled,
            "reinstalling the same rules keeps cached verdicts"
        );
        install(Vec::new());
        let disabled = generation();
        assert_ne!(disabled, enabled, "withdrawing a detector");
        install(rules());
        assert_ne!(generation(), disabled, "returning the same detector");
    }

    /// A cached verdict is only reusable under the detector that produced it, so
    /// replacing an agent's rules must change the observation key even though the
    /// agent name and the screen are unchanged.
    #[test]
    #[serial_test::serial(hook_base)]
    fn replacing_rules_changes_the_observation_key() {
        let key = |agent: &str| {
            detector(agent).map(|detector| {
                detector.observation_key(&super::super::Observation::new("π", None))
            })
        };
        install(vec![(
            "declared-cache".to_string(),
            "test.plugin".to_string(),
            vec![contains(Status::Running, "working")],
        )]);
        let before = key("declared-cache");
        assert!(before.is_some(), "a declared detector has a cache identity");
        install(vec![(
            "declared-cache".to_string(),
            "test.plugin".to_string(),
            vec![contains(Status::Running, "busy")],
        )]);
        assert_ne!(before, key("declared-cache"));
        install(Vec::new());
    }
}
