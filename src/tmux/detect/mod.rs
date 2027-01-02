//! Manifest-driven pane status detection: each agent's rules
//! (`manifests/<agent>.toml`) name a state, a screen `region`, a priority and
//! a matcher; the highest matching priority wins. The hook file is a rule too.

mod adapter;
mod declared;
mod input_line;
mod manifest;
mod region;

use std::collections::HashMap;
use std::sync::LazyLock;

use aoe_plugin_api::agent_integration::AgentDetectionDeclaration;

use crate::session::Status;
use adapter::Adapter;
pub use adapter::CapturePolicy;
pub use input_line::{InputLine, InputLineWait};
pub use manifest::HookObservation;
use manifest::Manifest;
use region::Rows;

const MANIFEST_SOURCES: &[(&str, &str, &Adapter)] = &[
    (
        "claude",
        include_str!("manifests/claude.toml"),
        &adapter::PLAIN,
    ),
    (
        "cursor",
        include_str!("manifests/cursor.toml"),
        &adapter::PLAIN,
    ),
    (
        "opencode",
        include_str!("manifests/opencode.toml"),
        &adapter::PLAIN,
    ),
    ("vibe", include_str!("manifests/vibe.toml"), &adapter::PLAIN),
    (
        "droid",
        include_str!("manifests/droid.toml"),
        &adapter::PLAIN,
    ),
    (
        "gemini",
        include_str!("manifests/gemini.toml"),
        &adapter::PLAIN,
    ),
    ("qwen", include_str!("manifests/qwen.toml"), &adapter::PLAIN),
    (
        "copilot",
        include_str!("manifests/copilot.toml"),
        &adapter::PLAIN,
    ),
    (
        "antigravity",
        include_str!("manifests/antigravity.toml"),
        &adapter::PLAIN,
    ),
    (
        "hermes",
        include_str!("manifests/hermes.toml"),
        &adapter::PLAIN,
    ),
    ("pi", include_str!("manifests/pi.toml"), &adapter::PLAIN),
    (
        "codex",
        include_str!("manifests/codex.toml"),
        &adapter::PLAIN,
    ),
];

/// What one capture says about a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection<'a> {
    /// `None` for an agent-owned viewer: the last known status stands.
    pub status: Option<Status>,
    /// Read off the agent's live chrome, so it can publish without a second poll.
    pub visible: bool,
    pub rule: &'static str,
    /// Source text carried only by the selected Error rule's own evidence.
    pub diagnostic: Option<&'a str>,
    /// The agent's mode as its manifest's `[mode]` line reads it, whatever the status.
    pub mode: Option<&'a str>,
}

impl Detection<'_> {
    pub(crate) fn idle_by_default() -> Self {
        Self {
            status: Some(Status::Idle),
            visible: false,
            rule: "no_rule",
            diagnostic: None,
            mode: None,
        }
    }
}

/// Raw facts accompanying a pane capture. Configured rules do not depend on them.
pub struct Observation<'a> {
    title: &'a str,
    hook: Option<HookObservation>,
    title_unknown: bool,
    screen_unknown: bool,
}

impl<'a> Observation<'a> {
    pub fn new(title: &'a str, hook: Option<HookObservation>) -> Self {
        Self {
            title,
            hook,
            title_unknown: false,
            screen_unknown: false,
        }
    }

    /// [`Self::new`] for a title that may not have been read.
    pub fn with_title_read(title: Option<&'a str>, hook: Option<HookObservation>) -> Self {
        let observation = Self::new(title.unwrap_or_default(), hook);
        match title {
            Some(_) => observation,
            None => observation.without_title(),
        }
    }

    /// No title was read, so an idle rule cannot match on or against one.
    pub fn without_title(mut self) -> Self {
        self.title_unknown = true;
        self
    }

    /// The capture failed, so no rule that reads the screen can match, even one that a blank
    /// screen satisfies.
    pub fn without_screen(mut self) -> Self {
        self.screen_unknown = true;
        self
    }

    pub(super) fn screen_unknown(&self) -> bool {
        self.screen_unknown
    }

    pub fn hook(&self) -> Option<HookObservation> {
        self.hook
    }
}

/// The detector and adapter-defined identity of non-screen evidence, which a cached
/// verdict is only reusable under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationKey {
    detector: &'static str,
    /// The compiled detector itself, so replacing a plugin's declared rules invalidates a
    /// cached verdict even though the agent name and evidence are unchanged.
    identity: usize,
    /// The adapter's semantic identity of the non-screen evidence, when it has one.
    token: Option<u64>,
}

pub(super) struct Detector {
    manifest: Manifest,
    adapter: &'static Adapter,
}

impl Detector {
    pub(super) fn capture_policy(&self) -> CapturePolicy {
        self.adapter.capture
    }

    pub(super) fn screen_can_read_idle(&self) -> bool {
        self.manifest.screen_can_read_idle()
    }

    pub(super) fn reads_screen_only(&self, rule: &str) -> bool {
        self.manifest.reads_screen_only(rule)
    }

    pub(super) fn hook_age_bounds(&self) -> impl Iterator<Item = std::time::Duration> + '_ {
        self.manifest.hook_age_bounds()
    }

    pub(super) fn observation_key(&'static self, observation: &Observation<'_>) -> ObservationKey {
        ObservationKey {
            detector: &self.manifest.id,
            identity: std::ptr::from_ref(self) as usize,
            token: (self.adapter.observation_token)(observation),
        }
    }

    pub(super) fn mode_label<'a>(&self, screen: &'a str) -> Option<&'a str> {
        self.manifest.mode_label(screen)
    }

    pub fn detect<'a>(
        &'static self,
        screen: &'a str,
        observation: &Observation<'a>,
    ) -> Detection<'a> {
        let mode = self.mode_label(screen);
        let Some(evaluation) =
            (self.adapter.evaluate)(&self.manifest, Rows::new(screen), observation)
        else {
            return Detection {
                mode,
                ..Detection::idle_by_default()
            };
        };
        let rule = evaluation.rule;
        tracing::trace!(target: "tmux.status", "{} detection: rule {} matched", self.manifest.id, rule.id);
        Detection {
            status: (!rule.skip_state_update).then_some(rule.state).flatten(),
            visible: rule.visible,
            rule: rule.id.as_str(),
            diagnostic: evaluation.diagnostic,
            mode,
        }
    }
}

static MANIFESTS: LazyLock<HashMap<&'static str, Detector>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for (agent, source, adapter) in MANIFEST_SOURCES {
        match Manifest::parse(source, adapter.evidence_names) {
            Ok(manifest) => {
                debug_assert_eq!(&manifest.id, agent, "manifest id must match its file name");
                map.insert(*agent, Detector { manifest, adapter });
            }
            // Unreachable in a tested build (`manifests_compile`).
            Err(e) => tracing::error!(target: "tmux.status",
                "detection manifest for {agent} failed to compile, \
                 falling back to hookless idle: {e}"),
        }
    }
    map
});

/// A built-in manifest outranks a plugin's declared rules, unless the Session's launch owner
/// says otherwise: see [`declared_detector_of`].
pub(super) fn detector(agent: &str) -> Option<&'static Detector> {
    MANIFESTS.get(agent).or_else(|| declared::detector(agent))
}

/// The rules `owner` declared for `agent`, which outrank the built-in manifest for a Session
/// whose launch owner names that plugin id (ADR 0008).
pub(super) fn declared_detector_of(agent: &str, owner: &str) -> Option<&'static Detector> {
    declared::detector_of(agent, owner)
}

/// Replaces the pane rules plugins declared for their agents. An agent left out
/// stops being read from its pane.
pub fn install_declared_pane_rules(declarations: Vec<(String, String, AgentDetectionDeclaration)>) {
    declared::install(declarations);
}

/// The declared pane rules currently installed, for tests that restore them.
#[cfg(test)]
pub fn declared_pane_rules() -> Vec<(String, String, AgentDetectionDeclaration)> {
    declared::snapshot()
}

/// Detection from an agent's declared pane rules alone, `None` when it declares
/// none, so a caller can keep its own detector for every other agent. With `owner`, only
/// the rules that plugin declared count. A rule on evidence that `observation` lacks cannot match.
pub fn declared_detection<'a>(
    agent: &str,
    owner: Option<&str>,
    screen: &'a str,
    observation: &Observation<'a>,
) -> Option<Detection<'a>> {
    let detector = match owner {
        Some(plugin) => declared::detector_of(agent, plugin)?,
        None => declared::detector(agent)?,
    };
    Some(detector.detect(screen, observation))
}

pub(super) fn plain_capture_policy() -> CapturePolicy {
    adapter::PLAIN.capture
}

/// Whether the host compiles a manifest for `agent`, which is what a prompt
/// reading surface needs; [`has_detector`] also covers a plugin's declared rules.
pub fn has_manifest(agent: &str) -> bool {
    MANIFESTS.contains_key(agent)
}

/// Whether `plugin` has pane rules installed for `agent`.
pub fn declares_pane_rules(agent: &str, plugin: &str) -> bool {
    declared::detector_of(agent, plugin).is_some()
}

/// Whether any pane detector reads `agent`, built-in or declared.
pub fn has_detector(agent: &str) -> bool {
    detector(agent).is_some()
}

pub fn has_input_line(agent: &str) -> bool {
    detector(agent).is_some_and(|d| d.manifest.input_line.is_some())
}

/// What a coloured capture shows on the agent's input line; `Unknown` for an agent whose
/// manifest has no `[input_line]` table.
pub fn input_line(agent: &str, capture: &str) -> InputLine {
    match detector(agent).and_then(|d| d.manifest.input_line.as_ref()) {
        Some(prompt) => input_line::classify(prompt, capture),
        None => InputLine::Unknown,
    }
}

/// The text after the `[input_box]` prompt glyph on `line`; `None` when the agent's built-in
/// manifest declares no input box or the line does not start with the prompt. A plugin's
/// declared box only cuts regions.
pub fn submitted_prompt<'a>(agent: &str, line: &'a str) -> Option<&'a str> {
    strip_prompt(&MANIFESTS.get(agent)?.manifest, line)
}

fn strip_prompt<'a>(manifest: &Manifest, line: &'a str) -> Option<&'a str> {
    let prompt = &manifest.input_box.as_ref()?.prompt;
    let found = prompt.find(line)?;
    let end = found.end();
    let boundary = line[..end].ends_with(char::is_whitespace)
        || line[end..].chars().next().is_none_or(char::is_whitespace);
    boundary.then(|| &line[end..])
}

/// The verdict of a fixture run: the deciding rule and what it publishes.
pub struct FixtureDetection {
    pub rule: String,
    pub status: Option<Status>,
    pub visible: bool,
    pub diagnostic: Option<String>,
}

/// A fixture run: the deciding rule, `None` when no rule matches, and the `[mode]` reading,
/// which does not depend on a rule.
pub struct FixtureReport {
    pub detection: Option<FixtureDetection>,
    pub mode: Option<String>,
}

/// Evaluate manifest `source` over a capture with the plain surface adapter, so a manifest
/// under development can be tried against a saved pane.
pub fn detect_with_manifest_source(
    source: &str,
    pane: &str,
    observation: &Observation<'_>,
) -> anyhow::Result<FixtureReport> {
    let manifest = Manifest::parse(source, adapter::PLAIN.evidence_names)?;
    let screen = crate::tmux::utils::strip_ansi(pane);
    let detection =
        (adapter::PLAIN.evaluate)(&manifest, Rows::new(&screen), observation).map(|evaluation| {
            let rule = evaluation.rule;
            FixtureDetection {
                rule: rule.id.clone(),
                status: (!rule.skip_state_update).then_some(rule.state).flatten(),
                visible: rule.visible,
                diagnostic: evaluation.diagnostic.map(str::to_owned),
            }
        });
    Ok(FixtureReport {
        detection,
        mode: manifest.mode_label(&screen).map(str::to_owned),
    })
}

#[cfg(any(test, debug_assertions))]
pub fn submitted_prompt_from_source<'a>(source: &str, line: &'a str) -> Option<&'a str> {
    let manifest = Manifest::parse(source, adapter::PLAIN.evidence_names).expect("manifest");
    strip_prompt(&manifest, line)
}

/// Evaluate an agent manifest over an ANSI-stripped capture.
pub fn detect<'a>(
    agent: &str,
    screen: &'a str,
    observation: &Observation<'a>,
) -> Option<Detection<'a>> {
    Some(detector(agent)?.detect(screen, observation))
}

/// A leaked detector outside the process-wide registry, for a one-shot read and for tests.
pub(super) fn compile_declared(
    agent: &str,
    detection: &AgentDetectionDeclaration,
) -> anyhow::Result<&'static Detector> {
    Ok(Box::leak(Box::new(declared::compile(agent, detection)?)))
}

/// Whether one named rule matches, so fixtures prove they carry their signal.
#[cfg(test)]
pub(crate) fn rule_matches(
    agent: &str,
    rule_id: &str,
    screen: &str,
    osc_title: &str,
    hook: Option<HookObservation>,
) -> bool {
    let detector = detector(agent).expect("agent has a manifest");
    let observation = Observation::new(osc_title, hook);
    (detector.adapter.rule_matches)(&detector.manifest, rule_id, Rows::new(screen), &observation)
}

#[cfg(test)]
pub(crate) fn rule_max_age(agent: &str, rule_id: &str) -> Option<std::time::Duration> {
    detector(agent)
        .expect("agent has a manifest")
        .manifest
        .rule(rule_id)
        .expect("rule exists")
        .max_age
}

#[cfg(test)]
mod tests {
    use super::adapter::CaptureScope;
    use super::*;

    #[test]
    fn input_box_geometry_comes_from_the_manifest() {
        let source = r#"
id = "t"
[input_box]
prompt = '^\s*>\s'
chrome = ['^\[hint\]']

[[rules]]
id = "status_slot"
state = "running"
priority = 20
region = "last_non_empty_above_prompt_box"
contains = ["working"]

[[rules]]
id = "box_draft"
state = "waiting"
priority = 10
region = "prompt_box_body"
contains = ["draft"]
"#;
        let winner = |pane: &str| {
            detect_with_manifest_source(source, pane, &Observation::new("", None))
                .expect("manifest compiles")
                .detection
                .map(|d| d.rule)
        };
        for (name, pane, expected) in [
            // The configured chrome line above the box is skipped to reach the status slot.
            (
                "chrome skipped",
                "working on it\n[hint] press ? for help\n> typing",
                Some("status_slot"),
            ),
            ("box body", "all quiet\n> my draft", Some("box_draft")),
            // `❯` is not this manifest's prompt, so there is no box and no status slot.
            ("foreign glyph", "working on it\n❯ my draft", None),
        ] {
            assert_eq!(winner(pane).as_deref(), expected, "{name}");
        }
    }

    #[test]
    fn manifests_compile() {
        for (agent, source, adapter) in MANIFEST_SOURCES {
            Manifest::parse(source, adapter.evidence_names)
                .unwrap_or_else(|e| panic!("manifest {agent} failed to compile: {e}"));
        }
        assert_eq!(MANIFESTS.len(), MANIFEST_SOURCES.len());
    }

    #[test]
    fn diagnostic_belongs_to_the_winning_error_region() {
        static ADAPTER: Adapter = Adapter {
            capture: CapturePolicy {
                scope: CaptureScope::Visible,
                fetch_missing_title: false,
                observe_ownership: false,
            },
            evidence_names: &["primary", "secondary"],
            observation_token: |_| None,
            evaluate: |manifest, rows, observation| {
                let evidence = [
                    region::Evidence {
                        text: rows.non_empty.first().copied().unwrap_or(""),
                        bottom_offset: 1,
                        diagnostic: rows.non_empty.first().copied(),
                    },
                    region::Evidence {
                        text: rows.non_empty.get(1).copied().unwrap_or(""),
                        bottom_offset: 0,
                        diagnostic: rows.non_empty.get(1).copied(),
                    },
                ];
                let screen = region::Screen::new(rows, observation.title, &evidence);
                manifest
                    .evaluate(&screen, observation.hook)
                    .map(|rule| adapter::Evaluation::new(rule, &evidence))
            },
            rule_matches: |_, _, _, _| unreachable!(),
        };
        static DETECTOR: LazyLock<Detector> = LazyLock::new(|| Detector {
            adapter: &ADAPTER,
            manifest: Manifest::parse(
                r#"
id = "diagnostics"
[[rules]]
id = "first_error"
state = "error"
priority = 700
region = "evidence(primary)"
contains = ["first error"]
[[rules]]
id = "second_error"
state = "error"
priority = 800
region = "evidence(secondary)"
contains = ["second error"]
[[rules]]
id = "active"
state = "running"
priority = 900
region = "evidence(secondary)"
contains = ["running"]
[[rules]]
id = "dialog"
state = "waiting"
priority = 900
region = "evidence(secondary)"
contains = ["waiting"]
[[rules]]
id = "other_error"
state = "error"
priority = 900
region = "whole_recent"
contains = ["other error"]
all = [{ region = "evidence(primary)", contains = ["first error"] }]
[[rules]]
id = "viewer"
state = "error"
skip_state_update = true
priority = 1000
region = "evidence(secondary)"
contains = ["viewer"]
"#,
                ADAPTER.evidence_names,
            )
            .unwrap(),
        });
        for (pane, status, diagnostic) in [
            (
                "first error\nquiet",
                Some(Status::Error),
                Some("first error"),
            ),
            (
                "first error\nsecond error",
                Some(Status::Error),
                Some("second error"),
            ),
            ("first error\nrunning", Some(Status::Running), None),
            ("first error\nwaiting", Some(Status::Waiting), None),
            ("first error\nother error", Some(Status::Error), None),
            ("first error\nviewer", None, None),
        ] {
            let detection = DETECTOR.detect(pane, &Observation::new("", None));
            assert_eq!(detection.status, status, "{pane}");
            assert_eq!(detection.diagnostic, diagnostic, "{pane}");
        }
    }
}
