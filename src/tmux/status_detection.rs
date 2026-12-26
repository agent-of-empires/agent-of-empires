//! Pane status detection: configured status rules, then agent manifests.

use crate::session::{Instance, Status};

use super::detect::{
    CapturePolicy, Detection, Detector, HookObservation, Observation, ObservationKey,
};
use super::utils::strip_ansi;

/// How long a `running` hook write keeps its authority over a pane read by hand-written or
/// declared rules.
pub(crate) const LEGACY_RUNNING_HOOK_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(900);

impl HookObservation {
    pub(crate) fn running_expired(self) -> bool {
        self.status == Status::Running
            && self
                .age
                .is_some_and(|age| age >= LEGACY_RUNNING_HOOK_MAX_AGE)
    }
}

/// Configured rules for `(profile, tool)` outrank the built-in detector. `tool` alone cannot
/// prove a plugin launched the pane, so a declaration never outranks core here; see
/// [`detect_status_from_content_for`].
pub fn detect_status_from_content_in(profile: &str, content: &str, tool: &str) -> Status {
    detect_status_owned(profile, content, tool, None)
}

/// As [`detect_status_from_content_in`] for `instance`'s pane: the pane rules of the plugin
/// that launched it outrank core's detector while that declaration stands (ADR 0008).
pub fn detect_status_from_content_for(
    instance: &Instance,
    profile: &str,
    content: &str,
    tool: &str,
) -> Status {
    detect_status_owned(profile, content, tool, declared_owner(instance, tool))
}

/// The plugin whose declared rules read `instance`'s pane as `agent`, if any.
fn declared_owner<'i>(instance: &'i Instance, agent: &str) -> Option<&'i str> {
    if agent != instance.tool || !instance.declared_detection_wins() {
        return None;
    }
    instance
        .launch_declaration
        .as_ref()
        .map(|owner| owner.plugin.as_str())
}

fn detect_status_owned(profile: &str, content: &str, tool: &str, owner: Option<&str>) -> Status {
    // capture-pane runs with -e, so colors would split plain substring matches.
    let clean = strip_ansi(content);
    if let Some(status) = super::status_rules::detect(profile, tool, &clean) {
        return status;
    }
    if let Some(detection) =
        owner.and_then(|plugin| super::detect::declared_detection(tool, Some(plugin), &clean))
    {
        return detection.status.unwrap_or(Status::Idle);
    }
    // A launch-only declaration hides the fallback from the agent list, but a
    // pane running that fallback still needs its detector: without it a Running
    // pane reads as Idle, and Smart rename would run its one-shot mid-turn.
    match crate::agents::get_agent(tool).or_else(|| crate::plugin::bundled_agents::definition(tool))
    {
        Some(agent) => (agent.detect_status)(&clean),
        // A plugin-declared agent has no registry row, so its own pane rules
        // are the only detector it has, and only while no custom command of that
        // name replaces the program they describe.
        None if detector_applies(profile, tool) => {
            super::detect::declared_detection(tool, None, &clean)
                .and_then(|detection| detection.status)
                .unwrap_or(Status::Idle)
        }
        None => Status::Idle,
    }
}

/// Whether `detect_status_from_content_in` has a detector for `tool`, rather than
/// answering Idle for lack of one. Configured status rules are checked separately.
pub(crate) fn has_pane_detector(profile: &str, tool: &str) -> bool {
    crate::agents::get_agent(tool).is_some()
        || crate::plugin::bundled_agents::definition(tool).is_some()
        || detector_applies(profile, tool)
}

/// Whether a pane detector reads `agent` under `profile`'s configuration. A built-in
/// manifest or agent always does; a plugin's declared rules stand aside when the profile
/// launches its own command under that name, because they describe a different program.
pub fn detector_applies(profile: &str, agent: &str) -> bool {
    super::detect::has_manifest(agent)
        || (super::detect::has_detector(agent)
            && !crate::plugin::agent_integration::profile_launches_own_command(profile, agent))
}

/// One policy and detector selection shared by polling and CLI captures.
pub struct DetectionPlan<'a> {
    profile: &'a str,
    rules_tool: &'a str,
    detector: Option<&'static Detector>,
    /// Reads the mode line even when configured rules decide the status.
    mode_detector: &'static Detector,
    declared_fallback: bool,
    /// A declaration's pane rules read the status, and the mode line stays core's.
    owned: bool,
}

impl<'a> DetectionPlan<'a> {
    /// `rules_tool` keys configured rules; `agent` follows the hook identity.
    pub fn for_manifest(profile: &'a str, rules_tool: &'a str, agent: &str) -> Option<Self> {
        if !detector_applies(profile, agent) {
            return None;
        }
        let detector = super::detect::detector(agent)?;
        let configured = super::status_rules::has_rules(profile, rules_tool);
        Some(Self {
            profile,
            rules_tool,
            detector: (!configured).then_some(detector),
            mode_detector: detector,
            declared_fallback: !configured && !super::detect::has_manifest(agent),
            owned: false,
        })
    }

    /// As [`Self::for_manifest`], except that the declared pane rules of the plugin that
    /// launched `instance` read its status while that declaration stands (ADR 0008). The mode
    /// line stays core's.
    pub fn for_instance(
        instance: &Instance,
        profile: &'a str,
        rules_tool: &'a str,
        agent: &str,
    ) -> Option<Self> {
        let mut plan = Self::for_manifest(profile, rules_tool, agent)?;
        if plan.detector.is_some() {
            if let Some(declared) = declared_owner(instance, agent)
                .and_then(|owner| super::detect::declared_detector_of(agent, owner))
            {
                plan.detector = Some(declared);
                plan.declared_fallback = false;
                plan.owned = true;
            }
        }
        Some(plan)
    }

    /// Configured rules carry no identity or age bound, so a verdict from them cannot be reused.
    pub fn uses_configured_rules(&self) -> bool {
        self.detector.is_none()
    }

    /// Identifies the detector in force; differs when an alias edit swaps it.
    pub fn detector_id(&self) -> Option<usize> {
        self.detector
            .map(|detector| std::ptr::from_ref(detector) as usize)
    }

    /// True when a manifest rule other than a hook or the title can read idle; a sandboxed resume
    /// is watched until it does, so adding one changes that agent's resume timing.
    pub fn screen_can_read_idle(&self) -> bool {
        self.detector.is_some_and(Detector::screen_can_read_idle)
    }

    pub fn capture_policy(&self) -> CapturePolicy {
        self.detector.map_or_else(
            super::detect::plain_capture_policy,
            Detector::capture_policy,
        )
    }

    /// Hook ages at which a manifest rule's verdict can change without a hook write.
    pub fn hook_age_bounds(&self) -> impl Iterator<Item = std::time::Duration> + '_ {
        self.detector
            .into_iter()
            .flat_map(|detector| detector.hook_age_bounds())
            .chain(self.owned.then_some(LEGACY_RUNNING_HOOK_MAX_AGE))
    }

    pub(crate) fn declared_wait(&self, status: Option<Status>) -> bool {
        self.declared_fallback && status == Some(Status::Waiting)
    }

    pub(crate) fn hook_before_pane(&self, hook: Option<HookObservation>) -> Option<Status> {
        hook.filter(|hook| self.declared_fallback && !hook.running_expired())
            .map(|hook| hook.status)
    }

    pub fn is_owned(&self) -> bool {
        self.owned
    }

    /// For an owned plan, what core's detector reads from the `visible` rows for an input check:
    /// a dialog it reads as waiting whatever the declared status or observation, or, when the
    /// declared read is `idle`, its prompt-box or title rule under the captured `observation`
    /// (ADR 0008).
    pub fn owned_input_read(
        &self,
        visible: &str,
        idle: bool,
        observation: &Observation<'_>,
    ) -> Option<(Status, &'static str)> {
        if !self.owned {
            return None;
        }
        let dialog = self
            .mode_detector
            .detect(visible, &Observation::new("", None, true));
        if dialog.status == Some(Status::Waiting) {
            return Some((Status::Waiting, dialog.rule));
        }
        if !idle {
            return None;
        }
        let core = self.mode_detector.detect(visible, observation);
        (core.status == Some(Status::Idle) && core.rule != Detection::idle_by_default().rule)
            .then_some((Status::Idle, core.rule))
    }

    pub fn observation_key(&self, observation: &Observation<'_>) -> Option<ObservationKey> {
        self.detector
            .map(|detector| detector.observation_key(observation))
    }

    /// `clean` is the original ANSI-stripped capture, before any surface masking.
    pub fn detect<'capture>(
        &self,
        clean: &'capture str,
        observation: &Observation<'capture>,
    ) -> Detection<'capture> {
        if let Some(status) = super::status_rules::detect(self.profile, self.rules_tool, clean) {
            return Detection {
                status: Some(status),
                visible: true,
                rule: "configured_status_rule",
                diagnostic: None,
                mode: self.mode_detector.mode_label(clean),
            };
        }
        self.detector.map_or_else(
            || Detection {
                mode: self.mode_detector.mode_label(clean),
                ..Detection::idle_by_default()
            },
            |detector| {
                let detection = detector.detect(clean, observation);
                if !self.owned {
                    return detection;
                }
                // A declaration carries no hook rule: a declared pane rule that matches decides,
                // else the hook does, unless it is a `running` write older than the bound.
                let matched = detection.rule != Detection::idle_by_default().rule;
                let hook = observation
                    .hook()
                    .filter(|hook| !matched && !hook.running_expired());
                let mode = self.mode_detector.mode_label(clean);
                match hook {
                    Some(hook) => Detection {
                        status: Some(hook.status),
                        visible: false,
                        rule: "owned_hook",
                        diagnostic: None,
                        mode,
                    },
                    None => Detection { mode, ..detection },
                }
            },
        )
    }
}

/// Run an agent's manifest over one capture, Idle when no rule matches.
pub fn detect_via_manifest(
    agent: &str,
    raw_content: &str,
    osc_title: &str,
    hook: Option<HookObservation>,
) -> Status {
    super::detect::detect(
        agent,
        &strip_ansi(raw_content),
        &Observation::new(osc_title, hook, true),
    )
    .and_then(|d| d.status)
    .unwrap_or(Status::Idle)
}

macro_rules! manifest_detectors {
    ($($name:ident => $agent:literal),* $(,)?) => {
        $(pub fn $name(raw_content: &str) -> Status {
            detect_via_manifest($agent, raw_content, "", None)
        })*
    };
}

// Stable `fn` pointers for the agent registry.
manifest_detectors! {
    detect_claude_status => "claude",
    detect_opencode_status => "opencode",
    detect_vibe_status => "vibe",
    detect_codex_status => "codex",
    detect_cursor_status => "cursor",
    detect_copilot_status => "copilot",
    detect_pi_status => "pi",
    detect_omp_status => "omp",
    detect_droid_status => "droid",
    detect_hermes_status => "hermes",
    detect_gemini_status => "gemini",
    detect_qwen_status => "qwen",
    detect_antigravity_status => "antigravity",
}

/// Agents whose status comes from hooks alone render no pane shape to parse.
pub fn detect_hook_only_status(_content: &str) -> Status {
    Status::Idle
}

pub fn detect_native_only_status(_content: &str) -> Status {
    Status::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn detection_plan_puts_configured_rules_and_the_title_in_reach() {
        const PROFILE: &str = "detection-plan-test";
        let _registry = super::super::status_rules::ProfileRegistryGuard::take(PROFILE);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_rules = vec![crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Waiting,
            contains: Some("deploy to prod?".to_string()),
            regex: None,
        }];
        super::super::status_rules::install_from_config(PROFILE, &config);

        let running = "\u{2736} Working\u{2026} (5s)\ndeploy to prod?\n";
        assert_eq!(
            detect_via_manifest("claude", running, "", None),
            Status::Running,
            "fixture invariant: the manifest alone reads this screen as Running"
        );
        let detection = DetectionPlan::for_manifest(PROFILE, "claude", "claude")
            .expect("claude has a manifest")
            .detect(running, &Observation::new("", None, true));
        assert_eq!(detection.status, Some(Status::Waiting));
        assert_eq!(detection.rule, "configured_status_rule");

        // Configured rules decide the status, never whether the mode line is read.
        let rule = "\u{2500}".repeat(40);
        let plan = DetectionPlan::for_manifest(PROFILE, "claude", "claude").unwrap();
        for (body, status) in [
            ("deploy to prod?", Status::Waiting),
            ("turn over", Status::Idle),
        ] {
            let screen =
                format!("{body}\n{rule}\n\u{276F} \n{rule}\n  \u{23F5}\u{23F5} auto mode on");
            let detection = plan.detect(&screen, &Observation::new("", None, true));
            assert_eq!(
                (detection.status, detection.mode),
                (Some(status), Some("auto mode on")),
                "{body}"
            );
        }

        let idle_screen = "turn over\n";
        let titled =
            DetectionPlan::for_manifest("no-rules-profile-for-title-test", "claude", "claude")
                .expect("claude has a manifest")
                .detect(idle_screen, &Observation::new("\u{2807}", None, true));
        assert_eq!(titled.status, Some(Status::Running));
        assert_eq!(titled.rule, "osc_title_working");
        assert_eq!(
            detect_via_manifest("claude", idle_screen, "", None),
            Status::Idle,
            "the same capture without the title is what the CLI used to report"
        );
    }

    #[test]
    #[serial_test::serial]
    fn detection_plan_forwards_the_manifest_hook_age_bounds() {
        const PROFILE: &str = "hook-bounds-test";
        let secs = std::time::Duration::from_secs;
        let manifest = super::super::detect::detector("claude").expect("claude has a manifest");
        let mut expected: Vec<_> = manifest.hook_age_bounds().collect();
        expected.sort();
        assert_eq!(
            expected,
            [secs(30), secs(900), secs(1800)],
            "fixture invariant"
        );

        let _registry = super::super::status_rules::ProfileRegistryGuard::take(PROFILE);
        let plan = DetectionPlan::for_manifest(PROFILE, "claude", "claude").unwrap();
        let mut bounds: Vec<_> = plan.hook_age_bounds().collect();
        bounds.sort();
        assert_eq!(bounds, expected);

        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_rules = vec![crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Waiting,
            contains: Some("x".to_string()),
            regex: None,
        }];
        super::super::status_rules::install_from_config(PROFILE, &config);
        let plan = DetectionPlan::for_manifest(PROFILE, "claude", "claude").unwrap();
        assert_eq!(plan.hook_age_bounds().count(), 0);
    }

    fn claude_rule_matches(rule: &str, content: &str) -> bool {
        super::super::detect::rule_matches("claude", rule, &strip_ansi(content), "", None)
    }

    fn vibe_rule_matches(rule: &str, content: &str) -> bool {
        super::super::detect::rule_matches("vibe", rule, &strip_ansi(content), "", None)
    }

    fn stale_wait() -> Option<super::super::detect::HookObservation> {
        hook(Status::Waiting, secs(600))
    }

    fn claude_rule(content: &str) -> &'static str {
        super::super::detect::detect(
            "claude",
            &strip_ansi(content),
            &Observation::new("", None, true),
        )
        .expect("claude has a manifest")
        .rule
    }

    fn claude_fresh_bound() -> std::time::Duration {
        super::super::detect::rule_max_age("claude", "hook_running_fresh")
            .expect("hook_running_fresh declares a bound")
    }

    fn hook(
        status: Status,
        age: Option<std::time::Duration>,
    ) -> Option<super::super::detect::HookObservation> {
        Some(super::super::detect::HookObservation { status, age })
    }

    fn secs(n: u64) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(n))
    }

    fn assert_all(detect: fn(&str) -> Status, expected: Status, fixtures: &[&str]) {
        for (i, content) in fixtures.iter().enumerate() {
            assert_eq!(detect(content), expected, "fixture {i}: {content}");
        }
    }

    fn assert_hook_all(
        agent: &str,
        hook: Option<super::super::detect::HookObservation>,
        expected: Status,
        panes: &[&str],
    ) {
        for (i, pane) in panes.iter().enumerate() {
            assert_eq!(
                detect_via_manifest(agent, pane, "", hook),
                expected,
                "{agent} fixture {i}: {pane}"
            );
        }
    }

    #[test]
    fn pane_fixture_table() {
        assert_all(detect_pi_status, Status::Running, &[PI_RUNNING_PANE]);
        assert_all(
            detect_pi_status,
            Status::Idle,
            &[PI_FINISHED_PANE_WITH_ACTIVITY_PROSE],
        );
        assert_all(detect_omp_status, Status::Idle, &[
            // activity timer without interrupt row
                "Completed response.\n⠸ 1s > historical timing\n╰─",
            // indented prose is not an interrupt row
                "  Completed response.\n⠸ 1s > historical timing\n╰─",
            // interrupt row without activity timer
                "⎋ Working…\nπ > idle status\n╰─",
            // digitless timer
                "⎋ Working…\n⠸ .s > model status\n╰─",
            // multi-decimal timer
                "⎋ Working…\n⠸ 1..2s > model status\n╰─",
            // leading-zero timer
                "⎋ Working…\n⠸ 01s > model status\n╰─",
            // duration prose below interrupt row
                "⎋ Working…\nThe probe took 1s > historical timing\n╰─",
            // stale interrupt rows around completed output
                "⎋ Working…\nDone. Wrote 3 files.\nesc Working...",
            // duration prose with a single-cell prefix
                "esc Working...\nx 30m saved per run",
            // active band pushed above current composer
                "⎋ Working…\n⠸ 1s > model status\nCompleted response.\n╭── π > idle ─╮\n╰─           ─╯",
            // persistent elapsed segment
                "⎋ Working…\nπ > RCA Slow Turn > ⏱ 5m\n╰─",
            // clock-only first segment
                "  ⎋ Working…\n\n❯\n ⏱ 5m · RCA Slow Turn",
            // nerd clock-only first segment
                "  󱊷 Working…\n\n❯\n  5m  RCA Slow Turn",
            // ascii clock-only first segment
                "  esc Working...\n\n>\n t: 5m > RCA Slow Turn",
            // decorated nerd clock-only first segment
                "  󱊷 Working…\n\n❯\n  5m  RCA Slow Turn",
            // decorated unicode clock-only first segment
                "  ⎋ Working…\n❯\n╭── ⏱ 5m ─╮\n╰─",
            // stale band with parked pi footer
                "─ Continue Autonomous · ⏱ 2h4m ─\n❯\n───────────────────────────────────\n π · 🖥 host",
            // parked claude shape at prompt
                "❯\n───────────────────────────────────\n π · 🖥 host",
            // stale parked spinner with prose mentioning esc to cancel
                "Some tool output: press (esc to cancel) to abort\n\
                 ❯\n\
                 ───────────────────────────────────\n\
                  ⠏ 28s · 🖥 host",
        ]);
        // Selector hints without an approval panel are prose, not a prompt.
        let box_ = "╭── π ─╮\n╰─ ─╯";
        let selector_hints = [
            format!("Quoted UI:\nApprove and execute\nRefine plan\nSave and quit\ntab regions · esc cancel\n{box_}"),
            format!("The instructions said: Enter select · n note\n{box_}"),
            "╭── π  > approve and execute the migration ─╮\n│ then refine plan wording                    │\n╰─                                           ─╯".to_string(),
            format!("Options were:\n> Approve and execute\nor Refine plan\n{box_}"),
            format!("| > Approve and execute |\n|   Refine plan |\n|   Save and quit |\nPlan approved.\nrunning step 1\ndone\n{box_}"),
            format!("I approve and execute\nthen refine plan things\n{box_}"),
            format!("│ up/down navigate  enter select  esc cancel │\n{box_}"),
            format!("│ up/down navigate  enter select  esc cancel │\nI will approve or deny later\n{box_}"),
            format!("I would approve and execute refine plan steps\n{box_}"),
            "╭── π > GPT-5.6 Sol ─╮\n│ Enter select · n note while documenting the UI │\n│ second draft line │\n╰──────────────────╯"
                .to_string(),
            "│ Enter submit · ↑/↓ scroll · current prompt to answer │\n╭── \u{f0d57} > ─╮"
                .to_string(),
            format!("press enter to select an option\n{box_}"),
        ];
        assert_all(
            detect_omp_status,
            Status::Idle,
            &selector_hints
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert_all(
            detect_omp_status,
            Status::Waiting,
            &[
                "\
╭─ Ask ────────────────────────────────────────╮
│                                              │
│ Which database for the new service?          │
│                                              │
│  ❯ PostgreSQL                                │
│    SQLite                                    │
│    Other (type your own)                     │
│                                              │
│ Enter select · n note · ↑/↓ move · Esc       │
│                                              │
╰──────────────────────────────────────────────╯",
                "\
| Space toggle · Enter next · ↑/↓ move · Esc   |
+----------------------------------------------+",
                "\
│ Enter submit · ↑/↓ scroll · Esc              │
╰──────────────────────────────────────────────╯",
                "\
│ Finish or clear the current prompt to answer · Esc cancel │
╰──────────────────────────────────────────────╯",
                "\
╭─ Ask ────────────────────────────────────────╮
│ Enter select · n note · ↑/↓ move · Esc       │
╰──────────────────────────────────────────────╯
╭── π > draft ─────────────────────────────────╮
╰──────────────────────────────────────────────╯",
                "\
╭─ Ask ────────────────────────────────────────╮
│ Finish or clear the current prompt to answer · Esc cancel │
╰──────────────────────────────────────────────╯
╭── π > draft ─────────────────────────────────╮
╰──────────────────────────────────────────────╯",
            ],
        );
        assert_all(
            detect_claude_status,
            Status::Waiting,
            &[
                CLAUDE_FOLDER_TRUST_PROMPT,
                CLAUDE_FOLDER_TRUST_PROMPT_WRAPPED,
                CLAUDE_FOLDER_TRUST_PROMPT_NARROW,
            ],
        );
        // A trust prompt echoed during a live turn is not the dialog.
        let bodies = [
            " \u{276f} 1. Yes, I trust this folder\n   2. No, exit",
            "     \u{276f} 1. Yes, I trust this folder\n       2. No, exit",
            "  \u{276f} 1. Yes, I trust this folder\n    2. No, exit\n     test result: FAILED",
            " 1. Yes, I trust this folder is what you pick, and then\n 2. the session starts",
        ];
        let mut echoed = Vec::new();
        for body in bodies {
            let pane = format!(
                "\u{25cf} The first-run dialog reads:\n \
                 Quick safety check: Is this a project you created or one you trust?\n\
                 {body}\n \u{2736} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)\n   \
                 esc to interrupt\n"
            );
            echoed.push(pane);
        }
        assert_all(
            detect_claude_status,
            Status::Running,
            &echoed.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert_all(
            detect_cursor_status,
            Status::Running,
            &[
                "\
  Grepped \"legacy_engine\" in .

 ⠘⠣ Reading  6.66k tokens

  → Add a follow-up                                      ctrl+c to stop

  Composer 2.5 · 48.2%                                  Auto-run",
                "\
 ⠀⠞ Calling  23.62k tokens


  → Add a follow-up  ctrl+c to stop


  Composer 2.5 · 55.7% · 49 files edited  Auto-run
",
                "\
  Started processing the request.

  1 background task
  Composer 2.5 · 39.2% · 20 files edited  Auto-run
",
                "\
  ┌──────────────────────────────┐
  │ Editing src/app/submit/page.tsx
  └──────────────────────────────┘

 ⠘⠆ Editing  39.76k tokens",
            ],
        );
        assert_all(
            detect_cursor_status,
            Status::Idle,
            &[
                "  changes were allowed, shallow copy approved\n\n  \u{2192} Add a follow-up",
                "\
  → Add a follow-up


  1 background task
  Composer 2.5 · 39.2% · 20 files edited  Auto-run
",
                "\
  Finished the requested changes.

  → Add a follow-up

  Composer 2.5 · 60.9% · 4 files edited                 Auto-run",
                "\
 ⠘⠆ Editing  39.76k tokens

  Updated src/app/submit/page.tsx

  → Add a follow-up

  Composer 2.5 · 56.1% · 26 files edited  Auto-run",
            ],
        );
        assert_all(
            detect_cursor_status,
            Status::Waiting,
            &["\
Run this command?

> Allow this command
  Deny

enter to select · esc to cancel"],
        );
        assert_all(
            detect_claude_status,
            Status::Idle,
            &[
                "",
                "Some output\n> ",
                "file saved successfully",
                "✻ Worked for 1m 52s",
                "● Cooked for 30s",
                "· Brewed for 2m 10s",
                "* foo…",
                "* Cooked an amazing dish today…",
                "· Some random response text ending with…",
                "\
\u{25cf} The detector asks: Is this a project you created or
 one you trust? That phrase is the third arm.
 1. the first arm
 2. the second arm
",
                "\
 Q: what is this
 a project you created or one you trust is one you can vouch for.
 1. yes
",
                "\
✻ Churned for 1m 40s\n\
❯ \n\
  ◯ general-purpose  Summarize tmux module pub fns    1m 14s · ↓ 40.4k tokens",
            ],
        );
        assert_all(
            detect_claude_status,
            Status::Running,
            &[
                "✶ Working…\n  esc to interrupt",
                "Generating...\nctrl+c to interrupt",
                "✶ Working… (4s · ↓ 88 tokens)",
                "● Cooking… (12s · ↓ 1234 tokens)",
                "✶ Working…",
                "✻ Herding…",
                "● Pondering…",
                "· Sautéing…",
                "● Working…",
                "\
● The fixture renders these options:
  ❯ 1. Static plugin (comparator stays core)
    2. True-worker extraction
  and then the footer line:
  ⎿ 2052   Enter to select · ↑/↓ to navigate · Esc to cancel

✶ Herding… (12s · ↓ 1234 tokens)
  esc to interrupt",
                "\
  The footer reads \"Enter to select · ↑/↓ to navigate\" while parked.

✶ Working… (4s · ↓ 88 tokens)
  esc to interrupt",
                "\
  Here is the plan:
  1. Read the config
  2. Patch the parser

✶ Working… (4s · ↓ 88 tokens)
  esc to interrupt",
                "\
\u{25cf} The detector asks: Is this a project you created or
 one you trust? That phrase is the third arm.
 1. the first arm
 \u{2736} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)
   esc to interrupt
",
                "\
\u{25cf} The prompt asks: Is this a project you created or one you trust?
 The highlighted option reads Yes, I trust this folder.
 1. the first arm
 2. the second arm
 \u{2736} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)
   esc to interrupt
",
                "\
 \u{25cf} the answer the user gives is Yes,
 I trust this folder more than the upstream mirror. Is this a project
 you created or one you trust? was the wording.
 1. unrelated
 \u{2736} Working\u{2026} (3s)
   esc to interrupt
",
                "\
  2812 \u{276f} 1. Yes, I trust this folder
  2813   2. No, exit
\u{25cf} That is the fixture. Is this a project you created or one you trust?
 1. an unrelated list item
 \u{2736} Working\u{2026} (4s)
   esc to interrupt
",
                "\
\u{25cf} Here is what the docs show:
> 1. Yes, I trust this folder
> 2. No, exit
\u{25cf} And the question was: Is this a project you created or one you trust?
 \u{273b} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)
   esc to interrupt
",
                "\
\u{25cf} That is the fixture. Is this a project you created or one you trust?
 1. an unrelated list item
  2812 \u{276f} 1. Yes, I trust this folder
  2813   2. No, exit
 \u{273b} Working\u{2026} (4s)
   esc to interrupt
",
                "\
\u{25cf} The plan:
 1. read the prompt, which asks: Is this a project you created or one you trust?
 the highlighted option is Yes, I trust this folder
 and then we proceed.
 \u{273b} Working\u{2026} (9s)
   esc to interrupt
",
                "\
✻ Waiting for 1 background agent to finish\n\
❯ \n\
  ◯ general-purpose  Summarize tmux module pub fns    19s · ↓ 36.4k tokens",
            ],
        );
        assert_all(
            detect_claude_status,
            Status::Waiting,
            &[
                "\
  Bash command

    SANDBOX=aoe-sandbox-ee1a86c7
    echo \"checking sandbox gitconfig\"

  Do you want to proceed?
  ❯ 1. Yes
    2. No

  Esc to cancel · Tab to amend

✶ Herding… (53s · ↓ 7.0k tokens)
  Tip: Use /bts to ask a quick side question without interrupting Claude's current work",
                "\
  Do you want to make this edit to src/main.rs?
  ❯ 1. Yes
    2. Yes, allow all edits during this session (shift+tab)
    3. No, and tell Claude what to do differently (esc)

✶ Cooking… (8s · ↓ 412 tokens)",
                "\
  Would you like to proceed?
  ❯ 1. Yes, and auto-accept edits
    2. Yes, and manually approve edits
    3. No, keep planning",
                "\
  PREMISE GATE (your call, not auto-decided).
  So which shape do you actually want?

  ❯ 1. Static plugin (comparator stays core)
    2. True-worker extraction (as first scoped)
    3. Don't extract; ship the valuable byproducts

  Enter to select · ↑/↓ to navigate · Esc to cancel",
                "\
  How should the encryption key be managed?

  ❯ 1. Require OTARI_SECRET_KEY
    2. Auto-generate KEK to a file
    3. Auto-generate KEK in DB

  Enter to select · ↑/↓ to navigate · n to add notes · Tab to switch questions · Esc to cancel",
            ],
        );
        assert_all(
            detect_opencode_status,
            Status::Running,
            &[
                "Processing your request\nesc to interrupt",
                "Working... esc interrupt",
                "Generating ⠋",
                "Loading ⠹",
            ],
        );
        assert_all(
            detect_opencode_status,
            Status::Waiting,
            &[
                "allow this action? [y/n]",
                "continue? (y/n)",
                "△ Permission required\n  Allow once   Allow always   Reject",
                "task complete.\n>",
                "ready for input\n> ",
                "done! what else can i help with?\n>",
                "Select:\n❯ 1. Option A\n  2. Option B",
                "Task complete! What else can I help with?\n>",
                "Ready\n>>",
            ],
        );
        assert_all(
            detect_opencode_status,
            Status::Idle,
            &[
                "some random output",
                "file saved successfully",
                "The approved plan remains:",
                "the config will allow overrides",
                "No permission required to run the tests.",
            ],
        );
        assert_all(
            detect_vibe_status,
            Status::Idle,
            &[
                "some random output",
                "file saved successfully",
                "Done!",
                "main · 3 files changed",
            ],
        );
        assert_all(
            detect_codex_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "thinking about your request",
                "working on task",
                "generating ⠋",
                "⠋ thinking about your request",
                "• Working (4s • esc to interrupt)",
                r#"
│ model:     gpt-5.4-mini medium   /model to change │
│ directory: ~/tomatom/connector-plus-shopty/shopty │
╰───────────────────────────────────────────────────╯

  Tip: Start a fresh idea with /new; the previous session stays in history.

Token usage: total=36,319 input=35,006 (+ 79,744 cached) output=1,313 (reasoning 234)
To continue this session, run codex resume 019e270b-5139-7752-ac61-86fe4bb5170c


› look into possible pain points in our api endpoints here


• I’m going to inspect the API modules and their shared base classes first, then trace any authentication, response, and
  routing patterns that could create recurring pain points. After that I’ll summarize the concrete risks with file references.

• Explored
  └ Search class .*ApiActions|BaseJsonApiActions|renderJsonResponse|requireAuthentication|api/|api[A-Z] in plugins

───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────

• I found the shared API base and the routing map; next I’m checking whether there are known project-specific caveats in memory
  and then I’ll inspect the base class and a few representative endpoints for consistency problems.

• Working (4s • esc to interrupt)


› Summarize recent commits

  gpt-5.4-mini medium · ~/tomatom/connector-plus-shopty/shopty
"#,
                r#"
› Run the tests

• Running command: cargo test (18s • esc to interrupt)
  output line 01
  output line 02
  output line 03
  output line 04
  output line 05
  output line 06
  output line 07
  output line 08
  output line 09
  output line 10
  output line 11
  output line 12
  output line 13
  output line 14
  output line 15

› Summarize recent commits

  gpt-5.5 high · ~/appsSource/agent-of-empires
"#,
                r#"
  Note: git status still shows MM src/tmux/status_detection.rs, meaning earlier staged changes exist and this latest fix is
  unstaged on top.

─ Worked for 1m 22s ───────────────────────────────────────────────────────────────────────────────────────────────────────────


› asd


• No action taken.

>> Code review started: staged changes <<

• Ran git diff --staged --stat && git diff --staged --
  └  src/tmux/status_detection.rs | 205 +++++++++++++++++++++++++++++++++++++++++--
     1 file changed, 198 insertions(+), 7 deletions(-)
    … +253 lines (ctrl + t to view transcript)

         #[test]

• Explored
  └ Read status_detection.rs
    Search ctrl+c to interrupt\|Running (\|Running command\|esc to interrupt\|Working ( in .

• Starting MCP servers (1/2): sentry (31s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close


› Run /review on my current changes

  gpt-5.5 high · ~/appsSource/agent-of-empires
"#,
                r#"
› Run /review on my current changes

• Starting MCP servers (1/2): sentry (31s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close
  output line 01
  output line 02
  output line 03
  output line 04
  output line 05
  output line 06
  output line 07
  output line 08
  output line 09
  output line 10
  output line 11
  output line 12
  output line 13
  output line 14
  output line 15

› Summarize recent commits

  gpt-5.5 high · ~/appsSource/agent-of-empires
"#,
                r#"
  Question 1/1 (1 unanswered)
  Do you want apple, banana, orange, or something else?

  › 1. Apple (Recommended)  Pick apple for the default simple choice.
    2. Banana               Pick banana for a second common option.
    3. Orange               Pick orange for a citrus option.
    4. None of the above    Optionally, add details in notes (tab).

  tab to add notes | enter to submit answer | esc to interrupt

› Apple

• Working (4s • esc to interrupt)
"#,
            ],
        );
        assert_all(
            detect_codex_status,
            Status::Waiting,
            &[
                "run this command? (y/n)",
                "\u{25cf} 1. Allow once\n  2. Allow always",
                "execute this action? [y/n]",
                r#"
■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to report the issue.

› Try again

run this command? (y/n)
"#,
                "\
  Question 1/1 (1 unanswered)
  Which fruit do you want?

  › 1. Banana (Recommended)  Choose banana.
    2. Orange                Choose orange.
    3. Apple                 Choose apple.
    4. None of the above     Optionally, add details in notes (tab).

  tab to add notes | enter to submit answer | esc to interrupt
",
                "\
  › 1. Yes
    2. No
    3. Maybe
",
            ],
        );
        assert_all(
            detect_codex_status,
            Status::Idle,
            &[
                "file saved",
                "random output text",
                "based on your working example, aliases are safest",
                "braille spinner characters like ⠋, ⠙, etc.",
                "• I found the shared API base and the routing map",
                "• Starting MCP servers can take a while",
                "• Running command examples can be misleading",
                "ready\ncodex>",
                "done\n>",
                "› Find and fix a bug in @filename",
                "› Run /review on my current changes",
                r#"
• Fixed and staged src/tui/home/render.rs:695. The margin span now uses Span::raw(" "), avoiding clippy::repeat_once.

  Verification passed: cargo clippy --lib -- -D warnings.


› Find and fix a bug in @filename

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                r#"
• You picked: Banana.


› Run /review on my current changes

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                r#"
  If your API supports an array/operator filter like value_in, then this could be shorter,
  but based on your working example, aliases are the safest GraphQL-native way to query all of them in one request.


› asdasd


■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to report the issue.


› dasdasd

  gpt-5.5 medium · ~/tomatom/connector-plus-shopty/shopty
"#,
                r#"
■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to report the issue.

› Try again

• No action taken.

› What next?
"#,
                r#"
  Note: git status still shows MM src/tmux/status_detection.rs, meaning earlier staged changes exist and this latest fix is
  unstaged on top.

• Working (4s • esc to interrupt)

─ Worked for 1m 22s ───────────────────────────────────────────────────────────────────────────────────────────────────────────


› asd


• No action taken.

  gpt-5.5 high · ~/appsSource/agent-of-empires
"#,
                r#"
  tmux capture-pane -p -e -S -50

  Then it strips ANSI and runs the detector for that agent.
  See src/tmux/session.rs:290 and src/tmux/
  status_detection.rs:38.

  For Codex specifically, active work is detected from:

  - esc to interrupt
  - ctrl+c to interrupt
  - recent status-like lines starting with working, thinking,
    processing, or generating
  - braille spinner characters like ⠋, ⠙, etc.

  That logic is in src/tmux/status_detection.rs:344.

  If those running signals are not present, it then checks
  waiting signals like approvals or numbered choices.
  If none match, it falls back to Idle.

  So this is not OS process-state detection like “is the
  process using CPU.” It is mostly agent UI/state detection
  from hooks or tmux pane text.

──────────────────────────────────────────────────────────────


› Run /review on my current changes

  gpt-5.5 high · ~/appsSource/agent-of-empires
"#,
            ],
        );
        assert_all(
            detect_gemini_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "generating ⠋",
                "working ⠹",
            ],
        );
        assert_all(
            detect_gemini_status,
            Status::Waiting,
            &[
                "run this command? (y/n)",
                "\u{25cf} 1. Allow once\n  2. Allow always",
                "execute this action? [y/n]",
                "ready\n>",
            ],
        );
        assert_all(
            detect_gemini_status,
            Status::Idle,
            &["file saved", "random output text"],
        );
        assert_all(
            detect_copilot_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "Thinking about your request",
                "working ⠋",
                "loading ⠹",
                "┃\n◎ Working esc cancel    MAI-Code-1-Flash",
            ],
        );
        assert_all(
            detect_copilot_status,
            Status::Waiting,
            &[
                "run command? (y/n)",
                "Allow this tool to run?",
                "Do you want to run this command?\n\u{276f} 1. Yes\n  \
                    2. Yes, and approve `ls` for the rest of the running session\n  \
                    3. No, and tell Copilot what to do differently (Esc)",
                "pick an option\nenter to select",
                "done\n>",
                "done\ncopilot>",
                "answer text\n┃\n/ commands · ? help · tab next tab",
                "> summarize the readme\n\
                    ◎ Working esc cancel    MAI-Code-1-Flash\n\
                    Here is the summary. ⠋\n\
                    It covers setup and usage.\n\
                    More detail follows here.\n\
                    ┃\n\
                    / commands · ? help · tab next tab",
                "> summarize the readme\n\
                           ◎ Working esc cancel\n\
                           Here is the summary.\n\
                           It covers setup and usage.\n\
                           More detail follows here.\n\
                           >",
            ],
        );
        assert_all(
            detect_copilot_status,
            Status::Idle,
            &[
                "file saved",
                "random output text",
                "need more? help is available; use tab next tab to switch",
                "You can approve it for the rest of the running session, or tell Copilot what to do differently.",
            ],
        );
        assert_all(
            detect_pi_status,
            Status::Running,
            &[
                "generating ⠋",
                "loading ⠹",
                "processing request\nesc to interrupt",
                "thinking about code",
                "reading file.ts",
            ],
        );
        assert_all(
            detect_pi_status,
            Status::Waiting,
            &[
                "done\n>",
                "ready\n> ",
                "complete\npi>",
                "reading config.toml\nDone.\n>",
            ],
        );
        assert_all(
            detect_pi_status,
            Status::Idle,
            &["file saved", "random output text"],
        );
        assert_all(
            detect_droid_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "thinking about your request",
                "working on task",
                "executing command",
                "generating ⠋",
            ],
        );
        assert_all(
            detect_droid_status,
            Status::Waiting,
            &[
                "run this command? (y/n)",
                "\u{25cf} 1. Allow once\n  2. Allow always",
                "execute this action? [y/n]",
                "Command to approve\n  ls -la\n\n\u{276f} Yes, allow\n  Yes, and always allow low\n  \
                    No, cancel\n\n\u{2191}\u{2193} navigate \u{b7} Enter select \u{b7} Esc cancel",
                "ready\ndroid>",
                "done\n>",
            ],
        );
        assert_all(
            detect_droid_status,
            Status::Idle,
            &[
                "file saved",
                "random output text",
                "Yes, allow it only after review\nNo, cancel the job if it hangs",
            ],
        );
        assert_all(
            detect_hermes_status,
            Status::Running,
            &[
                "◜ (｡•́︿•̀｡) pondering... (1.2s)",
                "◠ (⊙_⊙) contemplating... (2.4s)",
                "✧٩(ˊᗜˋ*)و✧ got it! (3.1s)",
                "┊ 💻 terminal 'ls -la' (0.3s)",
                "┊ 🔍 web_search (1.2s)",
                "reasoning…",
                "pondering the question",
                "analyzing the codebase",
                "computing result",
                "┊ some response\n❯ Ctrl+C to interrupt…",
                "─ (¬‿¬) reasoning…\n❯ Ctrl+C to interrupt…",
            ],
        );
        assert_all(
            detect_hermes_status,
            Status::Idle,
            &[
                "some output\n❯",
                "some output\n❯ ",
                "some output\n⚡",
                // No prompt: `ready_prompt` would outrank the approval rule.
                "changes were allowed, shallow copy approved",
                "pondering the question\ntask complete\n❯",
                "anything",
                "",
                "task completed successfully",
            ],
        );
        assert_all(
            detect_qwen_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "⠋ Thinking about your request",
                "working ⠋",
                "loading ⠹",
                "⠹ Generating code\nesc to interrupt",
                "⠧ Reading file.rs",
            ],
        );
        assert_all(
            detect_qwen_status,
            Status::Waiting,
            &[
                "run command? (y/n)",
                "Allow execution of: 'ls'?\n\u{25cf} 1. Yes, allow once",
                "pick an option\nenter to select",
                "done\n>",
                "done\nqwen>",
                "Select:\n❯ 1. Option A\n  2. Option B",
                "Select Authentication Method\n› 1. Alibaba ModelStudio",
            ],
        );
        assert_all(
            detect_qwen_status,
            Status::Idle,
            &["file saved", "random output text"],
        );
        assert_all(
            detect_antigravity_status,
            Status::Waiting,
            &[
                "\
     ▄▀▀▄
    ▀▀▀▀▀▀

 Welcome to the Antigravity CLI. You are currently not signed in.

 ⣻  Signing in...",
                "\
Accessing workspace:

/tmp/aoe-agy-smoke-proj

Do you trust the contents of this project?

Antigravity CLI requires permission to read, edit, and execute files here.

> Yes, I trust this folder
  No, exit

  ↑/↓ Navigate · enter Confirm
                                                         Gemini 3.5 Flash (High)",
                "run command? (y/n)",
                "\
read_file
path: /workspace/secrets.env

⚠ Approval Required

> Yes, just this once
  Yes, allow always
  No, deny access",
                "I'll read that file now.\n awaiting user approval.",
                "\
\u{2503} self needs approval for Bash
\u{2503} \u{25cf} Bash(free -m)
\u{2503}
\u{2503} ctrl+k approve \u{b7} alt+j manage",
            ],
        );
        assert_all(
            detect_antigravity_status,
            Status::Running,
            &[
                "processing request\nesc to interrupt",
                "⠋ Thinking about your request",
                "\
  Applying patch to src/session/instance.rs

  → Add a follow-up                                      ctrl+c to stop",
                "\
  Generated summary for the previous step.

  Editing src/session/instance.rs",
            ],
        );
        assert_all(
            detect_antigravity_status,
            Status::Idle,
            &[
                "file saved",
                "random output text",
                "Running tests completed successfully.",
                "Reading config.toml finished.",
                "Editing src/session/instance.rs done.",
                "Testing finished with success.",
            ],
        );
        let completed = [
            "Running tests completed successfully.",
            "Reading config.toml finished.",
            "Editing src/app.rs done.",
            "Testing finished with success.",
        ];
        for tail in ["\n\n→ Add a follow-up", "\n  Composer 2.5"] {
            for phrase in completed {
                assert_eq!(
                    detect_cursor_status(&format!("{phrase}{tail}")),
                    Status::Idle,
                    "{phrase}{tail}"
                );
            }
        }
        assert_all(
            detect_hermes_status,
            Status::Waiting,
            &[
                "⚠️  DANGEROUS COMMAND: rm -rf /tmp\n[o]nce  |  [s]ession  |  [a]lways  |  [d]eny\nChoice [o/s/a/D]:",
                "dangerous command detected\nproceed?",
            ],
        );
        assert_all(
            detect_omp_status,
            Status::Idle,
            &["plain command output", "", " \n\t\n"],
        );
        assert_all(
            detect_vibe_status,
            Status::Waiting,
            &[
                "↑↓ navigate  Enter select  ESC reject",
                "⚠ bash command\nExecute this?",
                "› Yes\n  Yes and always allow bash for this session\n  No and tell the agent",
            ],
        );
        let padded = format!(
            "✶ Working… (4s · ↓ 88 tokens)\n  esc to interrupt\n{}",
            "\n".repeat(40)
        );
        assert_eq!(detect_claude_status(&padded), Status::Running);

        // ANSI is stripped before matching, including Claude 2.1.118's per-word colouring.
        for (tool, pane, expected) in [
            (
                "claude",
                "\x1b[38;5;174m✶\x1b[39m \x1b[38;5;180mWorking…\x1b[38;5;174m \x1b[38;5;246m(4s · ↓\x1b[39m \x1b[38;5;246m88 tokens)\x1b[39m\n\x1b[39m  \x1b[38;5;246mesc\x1b[39m \x1b[38;5;246mto\x1b[39m \x1b[38;5;246minterrupt\x1b[39m",
                Status::Running,
            ),
            (
                "opencode",
                "\x1b[38;2;39;62;94m⬝⬝⬝⬝⬝⬝⬝⬝\x1b[0m  \x1b[38;2;238;238;238mesc \x1b[38;2;128;128;128minterrupt\x1b[0m",
                Status::Running,
            ),
            (
                "opencode",
                "\x1b[38;2;255;255;255m⠋\x1b[0m generating",
                Status::Running,
            ),
            ("unknown_tool", "Processing ⠋", Status::Idle),
        ] {
            assert_eq!(
                detect_status_from_content_in("", pane, tool),
                expected,
                "{tool}: {pane:?}"
            );
        }
    }

    #[test]
    fn test_detect_claude_status_running_on_abbreviated_token_counter() {
        let long_turn_pane = "\
● Clippy clean on both; waiting on the base-commit control.\n\
  Ran 2 shell commands\n\
✻ Judging #3413 feedback… (22m 8s · ↓ 44.7k tokens)\n\
┌─────\n\
❯\n\
└─────\n\
  ⏵⏵ auto mode on";
        let cases = [
            ("issue pane", long_turn_pane),
            (
                "k suffix",
                "✶ Summarizing the findings… (53s · ↓ 7.0k tokens)",
            ),
            (
                "m suffix",
                "✶ Summarizing the findings… (4s · ↓ 1.2m tokens)",
            ),
            ("g suffix", "✶ Summarizing the findings… (4s · ↓ 3g tokens)"),
            (
                "integer k, no decimal",
                "✶ Summarizing the findings… (4s · ↓ 512k tokens)",
            ),
            (
                "wrap between duration and arrow",
                "(22m 8s\n↓ 44.7k tokens)",
            ),
            ("wrap inside seconds", "(22m 8\ns · ↓ 44.7k tokens)"),
        ];
        for (name, pane) in cases {
            assert_eq!(detect_claude_status(pane), Status::Running, "{name}");
        }
    }

    #[test]
    fn test_has_claude_live_token_counter_variants() {
        let cases = [
            ("plain integer", "(4s · ↓ 88 tokens)", true),
            ("multi-digit", "(12s · ↓ 1234 tokens)", true),
            ("decimal with k", "(53s · ↓ 7.0k tokens)", true),
            ("plain decimal", "(4s · ↓ 44.7 tokens)", true),
            ("integer with k", "(4s · ↓ 512k tokens)", true),
            ("decimal with m", "(4s · ↓ 1.2m tokens)", true),
            ("integer with g", "(4s · ↓ 3g tokens)", true),
            ("two-digit fraction", "(4s · ↓ 1.23m tokens)", true),
            (
                "wrapped before paren",
                "✻ Judging #3413 feedback… (4s · ↓ 88 tokens\n)",
                true,
            ),
            (
                "prose on the following line",
                "(4s · ↓ 88 tokens)\nRan 2 shell commands",
                true,
            ),
            (
                "wrapped across lines",
                "✶ Summarizing the findings… (22m 8s · ↓ 44.7k\ntokens)",
                true,
            ),
            ("empty duration", "(s · ↓ 88 tokens)", false),
            ("unit without own digits", "(22m s · ↓ 88 tokens)", false),
            ("no count", "(4s · ↓ tokens)", false),
            ("comma separator", "(4s · ↓ 12,345 tokens)", false),
            ("uppercase suffix", "(4s · ↓ 44.7K tokens)", false),
            ("non-digit count", "(4s · ↓ many tokens)", false),
            ("no opening paren", "summary: 4s · ↓ 88 tokens)", false),
            (
                "prose before the duration",
                "see issue s · ↓ 88 tokens)",
                false,
            ),
            ("double dot", "(4s · ↓ 44..7k tokens)", false),
            ("no digit after dot", "(4s · ↓ 44.tokens)", false),
            ("punctuation after paren", "(4s · ↓ 7.0k tokens),", false),
            ("quote after paren", "(4s · ↓ 88 tokens)\",", false),
            (
                "decoy anchor then real counter",
                "  ⏵⏵ bypass permissions on · ← for agents · ↓ to manage\n(4s · ↓ 88 tokens)",
                true,
            ),
            ("bare arrow in prose", "watch the ↓ 88 tokens) chart", false),
            ("prose after paren", "(4s · ↓ 88 tokens) renders", false),
            (
                "next line completes shape",
                "● The helper reads s · ↓ 42 tokens\n) -> Status {",
                false,
            ),
            (
                "middle dot arrow without duration",
                "chart · ↓ 88 tokens)",
                false,
            ),
            ("b suffix", "(4s · ↓ 512b tokens)", false),
        ];
        for (name, content, expected) in cases {
            assert_eq!(
                claude_rule_matches("live_token_counter", content),
                expected,
                "{name}"
            );
        }
    }

    fn claude_parked(status_slot: &str) -> String {
        let rule = "─".repeat(60);
        format!(
            "● Earlier prose.\n\n{status_slot}\n\n{rule}\n❯ \n{rule}\n  \
             ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n"
        )
    }

    /// #6910: a finished turn holds Running for a shell that may resume it. #3738: a shell that
    /// never ends (a dev server) must still settle on Idle.
    #[test]
    fn claude_background_shell_holds_running_for_a_bounded_time() {
        let limit = super::super::detect::rule_max_age("claude", "background_shell")
            .expect("background_shell declares a bound")
            .as_secs();
        for slot in [
            "✻ Worked for 21m 25s · 1 shell still running",
            "✻ Brewed for 17s · done 1:08 PM · 1 shell still running",
            "✻ Worked for 25s · 2 shells still running",
            "✻ Worked for 25s · 12 shells still running · 3 messages hidden (/focus to show)",
            "✻ Worked for 25s · 1 shell, 1 monitor still running",
        ] {
            let pane = claude_parked(slot);
            for (age, expected) in [
                (5, Status::Running),
                (limit - 1, Status::Running),
                (limit, Status::Idle),
                (24 * 3600, Status::Idle),
            ] {
                assert_eq!(
                    detect_via_manifest("claude", &pane, "", hook(Status::Idle, secs(age))),
                    expected,
                    "{age}s after the idle write: {slot}"
                );
            }
            assert_eq!(
                detect_via_manifest("claude", &pane, "", None),
                Status::Idle,
                "no write to measure from: {slot}"
            );
        }
        let ended =
            "✻ Worked for 25s · 1 shell still running\n\n● Build passed.\n\n✻ Worked for 4s";
        let footer_only = claude_parked("✻ Worked for 25s")
            .replace("· ← for agents", "· 5 shells · ← for agents");
        assert!(footer_only.contains("5 shells"), "fixture invariant");
        for pane in [claude_parked(ended), footer_only] {
            assert_eq!(
                detect_via_manifest("claude", &pane, "", hook(Status::Idle, secs(5))),
                Status::Idle,
                "{pane}"
            );
        }
    }

    /// #6910: the wait line also names workflows, alone or next to agents.
    #[test]
    fn claude_waiting_for_a_background_workflow_is_running() {
        for slot in [
            "✻ Waiting for 1 dynamic workflow to finish",
            "✻ Waiting for 3 dynamic workflows to finish",
            "✻ Waiting for 1 background dynamic workflow to finish",
            "✻ Waiting for 1 background agent and 1 dynamic workflow to finish",
            "✻ Waiting for 2 background agents and 3 dynamic workflows to finish",
            "✻ Waiting for 1 dynamic workflow to finish · 1 message hidden (/focus to show)",
            "✻ Waiting for background work to finish",
        ] {
            assert_eq!(
                detect_via_manifest(
                    "claude",
                    &claude_parked(slot),
                    "",
                    hook(Status::Idle, secs(5))
                ),
                Status::Running,
                "{slot}"
            );
        }
        for prose in [
            "● Waiting for 2 dynamic workflows to finish before merging",
            "● Waiting for background work to finish before merging",
            "Waiting for 1 dynamic workflow to finish",
        ] {
            assert!(
                !claude_rule_matches("background_agent_wait", &claude_parked(prose)),
                "{prose}"
            );
        }
    }

    /// #6910: long after the last hook write, with the title a host session keeps while it works,
    /// the spinner line is the only evidence of work.
    #[test]
    fn claude_task_labelled_spinner_is_running_without_a_busy_title() {
        let detect = |slot: &str| {
            detect_via_manifest(
                "claude",
                &claude_parked(slot),
                "✳ Brief.md task in /aoe/artifacts",
                hook(Status::Running, secs(60)),
            )
        };
        for label in [
            "Clauding",
            "Reviewing the status rules",
            "fix #6910: hold it",
        ] {
            for counter in [
                "1m 14s · ↓ 7.7k tokens · thinking with high effort",
                "1m 18s · ↓ 8.6k tokens · still thinking with high effort",
                "1m 19s · ↓ 8.1k tokens · thought for 4s",
                "1m 3s · ↓ 2.1k tokens · deep in thought",
                "1h 2m 3s · ↑ 431 tokens · wording (not seen yet)",
                "1m 23s · ↓ 8.5k tokens",
                "1m 3s ·\n↓ 2.1k tokens · still\nthinking",
            ] {
                let slot = format!("✽ {label}… ({counter})");
                assert_eq!(detect(&slot), Status::Running, "{slot}");
            }
        }
        for finished in [
            "✻ Worked for 21m 25s",
            "✻ Worked for 21m 25s · done 1:08 PM",
            "✻ Worked for 21m 25s · ↓ 9.5k tokens · thought for 4s",
            "✻ Worked for 21m 25s (21m 25s · ↓ 9.5k tokens · thought for 4s)",
        ] {
            assert_eq!(detect(finished), Status::Idle, "{finished}");
        }
        // Not a spinner line: a quoted one has text before the glyph.
        assert!(!claude_rule_matches(
            "labelled_spinner",
            "912a running | ✽ Reviewing the rules… (1m 3s · ↓ 2.1k tokens · thinking)"
        ));
    }

    /// An answer can quote a spinner line on a row of its own. A completion line under it ends the
    /// turn; rows under a live spinner do not.
    #[test]
    fn claude_spinner_quoted_above_a_completion_line_is_idle() {
        let quote = "✽ Reviewing the status rules… (1m 3s · ↓ 2.1k tokens · thinking)";
        for quoted in [quote.to_string(), format!("● It shows:\n\n  {quote}")] {
            for completion in ["✻ Worked for 25s", "✻ Worked for 21m 25s · done 1:08 PM"] {
                let pane = claude_parked(&format!("{quoted}\n\n{completion}"));
                for hook in [
                    None,
                    hook(Status::Idle, secs(5)),
                    hook(Status::Running, secs(60)),
                ] {
                    assert_eq!(
                        detect_via_manifest("claude", &pane, "✳ Status rules", hook),
                        Status::Idle,
                        "{hook:?}: {pane}"
                    );
                }
            }
        }
        for live in [
            quote.to_string(),
            quote.replace("Reviewing the status rules", "Wait for 30s timers"),
            format!("{quote}\n\n  ⎿  ◼ Review the status rules\n     ◻ Write results"),
            format!("{quote}\n  ⎿  Tip: Use /memory to view and manage Claude memory"),
        ] {
            let pane = claude_parked(&format!("✻ Worked for 25s\n\n❯ next\n\n{live}"));
            assert_eq!(
                detect_via_manifest("claude", &pane, "", hook(Status::Running, secs(60))),
                Status::Running,
                "{pane}"
            );
        }
    }

    /// Pane shape against the hook's last word, for Claude Code.
    #[test]
    fn claude_hook_reconciliation_table() {
        let parked_over_completion = "\
✻ Sautéed for 39s\n\
──────────────────────────────\n\
❯ stop the monitor\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on · PR #444 · 1 monitor · ← for agents · ↓ to manage";
        let monitor_over_completion = "\
✻ Sautéed for 39s · 1 monitor still running\n\
──────────────────────────────\n\
❯ stop the monitor\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on · PR #444 · 1 monitor · ← for agents · ↓ to manage";
        let streaming_over_prompt = "\
  prose still being generated by the model\n\
──────────────────────────────\n\
❯ stop the monitor\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on · PR #444 · 1 monitor · ← for agents · ↓ to manage";
        let clear_hint = "\
  PR #484 is green across all checks and ready for your call on merging.\n\
✻ Crunched for 10m 12s\n\
                                              new task? /clear to save 131.6k tokens\n\
──────────────────────────────\n\
❯ merge it\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #484 · ← for agents";
        let labeled_separator = "\
✻ Worked for 43s\n\
─────────────────────── rebrand-chord-charts-primary ──\n\
❯ merge it and confirm the deploy\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents";
        let streaming_over_chrome = "\
  prose still being generated by the model\n\
                                              new task? /clear to save 131.6k tokens\n\
─────────────────────── rebrand-chord-charts-primary ──\n\
❯ merge it\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #484 · ← for agents";
        let running_stale = hook(Status::Running, secs(120));
        let fresh_bound = claude_fresh_bound();
        let parked_at_prompt = "❯ \n\n  ? for shortcuts · ← for agents";
        // A standing waiting hook holds on a blank pane.
        assert_hook_all("claude", stale_wait(), Status::Waiting, &["", "   \n\n"]);
        assert_hook_all(
            "claude",
            hook(Status::Idle, None),
            Status::Idle,
            &["✻ Worked for 1m 52s\n❯\n  ? for shortcuts", "  \n \n"],
        );
        // A stale running hook yields to parked evidence under a typed prompt,
        // never to a blank pane, prose still streaming, or a running monitor.
        assert_hook_all(
            "claude",
            running_stale,
            Status::Idle,
            &[parked_over_completion, clear_hint, labeled_separator],
        );
        assert_hook_all(
            "claude",
            running_stale,
            Status::Running,
            &[
                "   \n\n  ",
                streaming_over_prompt,
                streaming_over_chrome,
                monitor_over_completion,
            ],
        );
        // The freshness bound is exclusive.
        assert_hook_all(
            "claude",
            hook(Status::Running, Some(fresh_bound)),
            Status::Idle,
            &[parked_at_prompt],
        );
        assert_hook_all(
            "claude",
            hook(
                Status::Running,
                Some(fresh_bound - std::time::Duration::from_secs(1)),
            ),
            Status::Running,
            &[parked_at_prompt],
        );
        let running = hook(Status::Running, None);
        let idle = hook(Status::Idle, None);
        let running_fresh = hook(Status::Running, secs(1));
        let running_stale = hook(Status::Running, secs(120));
        let running_old = hook(Status::Running, secs(300));
        assert_hook_all(
            "claude",
            running,
            Status::Waiting,
            &[
                // waiting on ask user question
                "\x1b[1m  Which approach do you prefer?\x1b[0m\n\
\x1b[1m❯ 1. First\x1b[0m\n    2. Second\n\n\
  Enter to select · ↑/↓ to navigate · Esc to cancel",
                // waiting on approval prompt
                "\x1b[1m  Do you want to proceed?\x1b[0m\n\
  ❯ 1. Yes\n    2. No\n\n  Esc to cancel · Tab to amend\n\
\x1b[38;5;174m✶\x1b[0m Herding… (53s · ↓ 7.0k tokens)",
            ],
        );
        assert_hook_all(
            "claude",
            running,
            Status::Running,
            &[
                // keeps running without prompt
                "✶ Working… (4s · ↓ 88 tokens)\n  esc to interrupt",
                // keeps running when new turn follows interrupt
                "  ⎿  Interrupted · What should Claude do instead?\n\
● Picking up where we left off\n\
✶ Herding… (3s · ↓ 42 tokens)\n  esc to interrupt",
            ],
        );
        assert_hook_all(
            "claude",
            idle,
            Status::Running,
            &[
                // running pane upgrades to running
                "✶ Working… (4s · ↓ 88 tokens)\n  esc to interrupt",
            ],
        );
        assert_hook_all(
            "claude",
            idle,
            Status::Waiting,
            &[
                // blocking prompt upgrades to waiting
                "\
  Do you want to proceed?\n\
  ❯ 1. Yes\n    2. No\n\n  Esc to cancel · Tab to amend",
            ],
        );
        assert_hook_all(
            "claude",
            idle,
            Status::Idle,
            &[
                // resists echoed running text
                "\
●  Read(src/tmux/status_detection.rs)\n\
  ⎿  2472:        let pane = \"✶ Working… (4s · ↓ 88 tokens)\\n  esc to interrupt\";\n\
  ⎿  +    if collapsed.contains(\"esc to interrupt\") {\n\
✻ Worked for 12s\n\
❯\n\
  ? for shortcuts",
            ],
        );
        assert_hook_all(
            "claude",
            stale_wait(),
            Status::Idle,
            &[
                // cleared on esc cancel
                "\x1b[1m> Tell me about the weather\x1b[0m\n\
● I'll pull that up.\n\n\
What should Claude do instead?\n❯\n  ? for shortcuts",
                // cleared at ready prompt
                "● Done for now.\n\n❯\n  ? for shortcuts",
            ],
        );
        assert_hook_all(
            "claude",
            stale_wait(),
            Status::Running,
            &[
                // resumed turn reads running
                "✶ Working… (4s · ↓ 88 tokens)\n  esc to interrupt",
            ],
        );
        assert_hook_all(
            "claude",
            stale_wait(),
            Status::Waiting,
            &[
                // keeps waiting while question on screen
                "\x1b[1m  Which approach do you prefer?\x1b[0m\n\
❯ 1. First\n    2. Second\n\n\
  Enter to select · ↑/↓ to navigate · Esc to cancel",
                // keeps waiting while approval on screen
                "\x1b[1m  Do you want to proceed?\x1b[0m\n\
  ❯ 1. Yes\n    2. No\n\n  Esc to cancel · Tab to amend",
            ],
        );
        assert_hook_all(
            "claude",
            running,
            Status::Idle,
            &[
                // idle on esc interrupt
                "\x1b[2m  ⎿  Interrupted · What should Claude do instead?\x1b[0m\n\n\
\x1b[1m❯ \x1b[0m\n\n  ? for shortcuts · ← for agents",
            ],
        );
        assert_hook_all(
            "claude",
            running_fresh,
            Status::Running,
            &[
                // trusts fresh running at idle prompt
                "❯ \n\n  ? for shortcuts · ← for agents",
            ],
        );
        assert_hook_all(
            "claude",
            running_stale,
            Status::Idle,
            &[
                // idle on stale running at idle prompt
                "\x1b[1m❯ \x1b[0m\n\n  ? for shortcuts · ← for agents",
                // idle after background agent finished
                "\
  The agent flagged two things worth noting about the module surface.\n\
✻ Churned for 1m 40s\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents · ↓ to manage\n\
  ● main\n\
  ◯ general-purpose  Summarize tmux module pub fns    1m 14s · ↓ 40.4k tokens",
                // ignores prose background wait mention
                "\
● Waiting for background agent results before summarizing.\n\
* Waiting for 2 background agents to finish before merging\n\
❯ \n\
  ? for shortcuts · ← for agents",
                // idle with frozen integer strip counter
                "\
✻ Churned for 12s\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents · ↓ to manage\n\
  ● main\n\
  ◯ general-purpose  Quick lookup    19s · ↓ 728 tokens",
                // idle in bypass mode with ghost text
                "\
✻ Churned for 1m 40s\n\
──────────────────────────────\n\
❯ Explain how the vt.rs VtChannel is shared across viewers\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
                // idle with typed text after turn end
                "\
✻ Cooked for 49s\n\
──────────────────────────────\n\
❯ this is some unsubmitted text i am typing while the agent works\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)",
            ],
        );
        assert_hook_all(
            "claude",
            running_old,
            Status::Running,
            &[
                // keeps running on background agent wait
                "\
● Agent(Summarize tmux module pub fns)\n\
  ⎿  Backgrounded agent (↓ to manage · ctrl+o to expand)\n\
● The background agent is running. I'll wait for its completion notification.\n\
✻ Waiting for 1 background agent to finish\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents · ↓ to manage\n\
  ● main\n\
  ◯ general-purpose  Summarize tmux module pub fns    19s · ↓ 36.4k tokens",
            ],
        );
        assert_hook_all(
            "claude",
            running_stale,
            Status::Running,
            &[
                // running with typed text while streaming
                "\
  signals onto a single channel. Applied to terminals, the idea was seductive: what if a\n\
  single physical terminal could host several independent logical sessions, each behaving\n\
  as though it had the machine to itself?\n\
──────────────────────────────\n\
❯ this is some unsubmitted text i am typing while the agent works\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)",
                // running in bypass mode while active
                "\
✽ Crunching… (19s · ↓ 166 tokens)\n\
  ⎿  Tip: Use /memory to view and manage Claude memory\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc to interrupt · ← for agents",
                // running during compaction
                "\
✢ Compacting conversation… (17s)\n\
❯ \n\
  ⏵⏵ auto mode on (shift+tab to cycle) · esc\n\
  to interrupt · ← for agents",
                // running with wrapped interrupt hint
                "\
❯ \n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc\n\
  to interrupt · ← for agents",
                // stale running keeps running while active
                "✶ Working… (90s · ↓ 4.1k tokens)\n  esc to interrupt",
            ],
        );
        assert_hook_all(
            "claude",
            running_stale,
            Status::Waiting,
            &[
                // waiting outranks mode cycle footer
                "\
Do you want to proceed?\n\
❯ 1. Yes\n\
  2. No\n\
──────────────────────────────\n\
  ⏸ plan mode on (shift+tab to cycle) · ← for agents",
            ],
        );

        // Non-running hooks pass through whatever the pane shows.
        assert_hook_all(
            "claude",
            hook(Status::Waiting, None),
            Status::Waiting,
            &[""],
        );
        assert_hook_all(
            "claude",
            hook(Status::Idle, None),
            Status::Idle,
            &["Do you want to proceed?\n1. Yes"],
        );
    }

    /// Pane shape against the hook's last word, for Codex.
    #[test]
    fn codex_hook_reconciliation_table() {
        let running_now = hook(Status::Running, secs(0));
        assert_hook_all(
            "codex",
            running_now,
            Status::Waiting,
            &[
                // waiting for plan radio input
                r#"
│                                                    │
│ model:     gpt-5.5 xhigh   fast   /model to change │
│ directory: ~/appsSource/agent-of-empires           │
╰────────────────────────────────────────────────────╯

  Tip: See the Codex keymap documentation for supported actions and examples.


› ask me something using codex radio button selection


• I tried to open the Codex radio selector, but request_user_input is unavailable in Default mode.

  To show actual radio buttons, switch this session to Plan mode and ask again.


› okay i switched to plan mode



  Question 1/1 (1 unanswered)
  Do you want apple, banana, orange, or something else?

  › 1. Apple (Recommended)  Pick apple for the default simple choice.
    2. Banana               Pick banana for a second common option.
    3. Orange               Pick orange for a citrus option.
    4. None of the above    Optionally, add details in notes (tab).

  tab to add notes | enter to submit answer | esc to interrupt
"#,
                // waiting for radio only input
                "\
  › 1. Yes
    2. No
    3. Maybe
",
            ],
        );
        assert_hook_all(
            "codex",
            running_now,
            Status::Running,
            &[
                // ignores stale radio prompt before activity
                r#"
  Question 1/1 (1 unanswered)
  Do you want apple, banana, orange, or something else?

  › 1. Apple (Recommended)  Pick apple for the default simple choice.
    2. Banana               Pick banana for a second common option.
    3. Orange               Pick orange for a citrus option.
    4. None of the above    Optionally, add details in notes (tab).

  tab to add notes | enter to submit answer | esc to interrupt

› Apple

• Working (4s • esc to interrupt)
"#,
                // keeps running after completed turn with new activity
                r#"
<< Code review finished >>

─ Worked for 7m 40s ──────────────────────────────────────────

› Implement the fix

• Working (4s • esc to interrupt)
"#,
                // keeps running after completed turn with plain new output
                r#"
─ Worked for 7m 40s ──────────────────────────────────────────

› Implement the fix

I’ll inspect the status detection path first and then adjust the idle override.
"#,
                // ignores stale interruption before activity
                r#"
■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to
report the issue.

› Try again

• Working (4s • esc to interrupt)
"#,
                // ignores stale interruption before approval
                r#"
■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to
report the issue.

› Try again

run this command? (y/n)
"#,
            ],
        );
        assert_hook_all(
            "codex",
            running_now,
            Status::Idle,
            &[
                // idle after cancelled radio prompt
                r#"
  Question 1/1 (1 unanswered)
  Do you want apple, banana, orange, or something else?

  › 1. Apple (Recommended)  Pick apple for the default simple choice.
    2. Banana               Pick banana for a second common option.
    3. Orange               Pick orange for a citrus option.
    4. None of the above    Optionally, add details in notes (tab).

  tab to add notes | enter to submit answer | esc to interrupt


■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to
report the issue.


› Write tests for @filename

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                // idle after wrapped esc interruption
                r#"
› something


■ Conversation interrupted - tell the model what to
do differently. Something went wrong? Hit `/feedback` to
report the issue.


› Write tests for @filename

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                // idle after wrapped interruption without glyph
                r#"
› something


Conversation interrupted - tell the model what to
do differently. Something went wrong? Hit `/feedback` to
report the issue.


› Write tests for @filename

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                // idle after esc interruption
                r#"
╭────────────────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.130.0)                         │
│                                                    │
│ model:     gpt-5.5 xhigh   fast   /model to change │
│ directory: ~/appsSource/agent-of-empires           │
╰────────────────────────────────────────────────────╯

  Tip: Use /rename to rename your threads for easier thread resuming.


› something


■ Conversation interrupted - tell the model what to do differently. Something went wrong? Hit `/feedback` to
report the issue.


› Write tests for @filename

  gpt-5.5 xhigh fast · ~/appsSource/agent-of-empires
"#,
                // idle after completed review
                r#"
>> Code review started: staged changes <<

• Ran git diff --stat
  └ 1 file changed, 3 insertions(+)

• Explored
  └ Read src/main.rs

<< Code review finished >>

──────────────────────────────────────────────────────────────

• No discrete correctness issues were found in the provided command changes.

─ Worked for 7m 40s ──────────────────────────────────────────

› Implement the fix

  gpt-5.5 xhigh fast · ~/project
"#,
                // idle after completed review without worked divider
                r#"
╭────────────────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.133.0)                         │
│                                                    │
│ model:     gpt-5.5 xhigh   fast   /model to change │
│ directory: ~/project                               │
╰────────────────────────────────────────────────────╯

  Tip: Use /rename to rename your threads for easier thread resuming.

>> Code review started: src/main.rs <<

<< Code review finished >>

• No discrete correctness issues were found in the provided command changes.

› Improve documentation in @filename

  gpt-5.5 xhigh fast · ~/project
"#,
            ],
        );

        // Generic pane states never override a running codex hook.
        assert_hook_all(
            "codex",
            running_now,
            Status::Running,
            &[
                "\n>> Code review started: staged changes <<\n\n<< Code review finished >>\n\n\
                 › Implement the review comment\n\n\
                 I’ll inspect the status detection path first and then adjust the idle override.\n",
                "run this command? (y/n)",
                "› Write tests for @filename",
                "file saved",
            ],
        );
        // Only running hooks are overridden by a question on screen.
        let question =
            "  Question 1/1 (1 unanswered)\n  Pick one\n\n  › 1. Apple\n    2. Banana\n\n\
                        \x20 tab to add notes | enter to submit answer | esc to interrupt\n";
        for status in [Status::Waiting, Status::Idle] {
            assert_hook_all("codex", hook(status, secs(0)), Status::Waiting, &[question]);
        }
    }

    /// A parallel MCP tool call's prompt: unnumbered options, `No` first.
    const CLAUDE_UNNUMBERED_MCP_PROMPT: &str = "\
 ⏺ Deleting the 132 artifacts in items 1–3 (A1–A24, B1–B86, U1–U22). You'll get a confirmation prompt
   for each one. Starting with A.

   Calling Claude Artifacts 8 times…

 ─────────────────────────────────────────────────────────────────────────────────────────────────────
  Tool use
  Claude Artifacts — Delete this artifact Tool: (MCP)
 ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
  slug: \"073593ee-0b37-47d9-bad4-5ad1ddc76fff\"
  artifact_title: \"What our data says about AI\"
 ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
  About the Claude Artifacts — Delete this artifact Tool:
  │ Permanently delete an artifact the user owns. Every version and file is removed, and its link
  │ stops working for everyone it was shared with. This cannot be undone. Call it only when the…
  (ctrl+o to expand description)

  Do you want to proceed?
  ❯ No
    Yes

  tab to amend · ctrl+x r to report unwanted prompt · esc to cancel
";

    #[test]
    fn claude_unnumbered_permission_prompt_reads_waiting() {
        let hooks = [
            None,
            stale_wait(),
            hook(Status::Running, secs(120)),
            hook(Status::Idle, None),
        ];
        for observed in hooks {
            for title in ["", "\u{2733} artifact cleanup"] {
                assert_eq!(
                    detect_via_manifest("claude", CLAUDE_UNNUMBERED_MCP_PROMPT, title, observed),
                    Status::Waiting,
                    "title {title:?}, hook {observed:?}"
                );
            }
        }
        let typed_reply = "\
⏺ Do you want to merge it?\n\
──────────────────────────────\n\
❯ No, wait for CI\n\
──────────────────────────────\n\
  ? for shortcuts";
        let quoted = "● The permission dialog reads:\n  Do you want to proceed?\n  ❯ No\n    Yes\n";
        let cases = [
            (typed_reply.to_string(), Status::Idle),
            (
                format!("{quoted}✶ Working… (4s · ↓ 88 tokens)\n  esc to interrupt"),
                Status::Running,
            ),
            (
                format!("{quoted}✻ Worked for 12s\n──────\n❯ \n──────\n  ? for shortcuts"),
                Status::Idle,
            ),
            (
                format!("{CLAUDE_UNNUMBERED_MCP_PROMPT}\n✶ Herding… (53s · ↓ 7.0k tokens)"),
                Status::Waiting,
            ),
        ];
        for (pane, expected) in cases {
            assert_eq!(detect_claude_status(&pane), expected, "{pane}");
        }
    }

    const CLAUDE_FOLDER_TRUST_PROMPT: &str = "\
 Accessing workspace:
 /tmp/scratch/exp
 Quick safety check: Is this a project you created or one you trust? (Like your
 own code, a well-known open source project, or work from your team). If not,
 take a moment to review what's in this folder first.
 Claude Code'll be able to read, edit, and execute files here.
 Security guide
 \u{276f} 1. Yes, I trust this folder
   2. No, exit
";

    /// Claude Code 2.1.349's first-run screens, 44 columns.
    const CLAUDE_THEME_SETUP: &str = "\
Welcome to Claude Code v2.1.349

 Let's get started.

 Choose the text style that looks best with
 your terminal
 To change this later, run /theme

 \u{276f} \u{2714} Auto (match terminal)
     Dark mode
     Light mode

 \u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}
  1  function greet() {
  2 -  console.log(\"Hello, World!\");
  2 +  console.log(\"Hello, Claude!\");
  3  }
 \u{254c}\u{254c}\u{254c}\u{254c}\u{254c}\u{254c}

 enter to continue \u{b7} ctrl+t to disable
 highlighting
";

    const CLAUDE_LOGIN_SETUP: &str = "\
 Select login method:

 \u{276f} 1. Claude account with subscription \u{b7}
      Individual, Team, or Enterprise
   2. Anthropic Console account \u{b7} API usage
      billing
";

    const CLAUDE_SECURITY_NOTES: &str = "\
 Security notes:

 1. Claude can make mistakes.
    You're responsible for Claude's actions and should always
    review them, especially when running code.

 2. Due to prompt injection risks, only use it with code you trust
    Learn more: https://code.claude.com/docs/en/security

 Press Enter to continue
";

    const CLAUDE_BYPASS_WARNING: &str = "\
  WARNING: Claude Code running in Bypass Permissions mode

  By proceeding, you accept all responsibility for actions taken while running in Bypass Permissions mode.

  \u{276f} No, exit
    Yes, I accept

  enter to confirm \u{b7} esc to cancel
";

    /// Claude Code 2.1.349's folder trust question, which starts on the refusal.
    const CLAUDE_FOLDER_TRUST_UNNUMBERED: &str = "\
 Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source
 project, or work from your team). If not, take a moment to review what's in this folder first.

 \u{276f} No, exit
   Yes, I trust this folder

 enter to confirm \u{b7} esc to cancel
";

    const CLAUDE_CONFIG_PICKER: &str = "\
\u{276f} /config
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
  Settings  Status   Config   Usage   Stats

  \u{2315} Search settings\u{2026}

  \u{276f} Auto-compact                                on
    Auto-compact window                         auto \u{203a}

  \u{2193} to navigate \u{b7} \u{2191} to switch tabs \u{b7} esc to go back
";

    const CLAUDE_ASSISTANT_QUOTING_THE_TRUST_OPTION: &str = "\
 I found the folder-trust handling in src/tmux/status_detection.rs. The two
 menu options Claude renders are:
   1. Yes, I trust this folder
   2. No, exit
 The detector matches those against the numbered-choice helper.
 \u{2736} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)
   esc to interrupt
";

    /// Codex 0.167.0 opening a fresh git repository, 72 columns.
    const CODEX_FOLDER_TRUST_PROMPT: &str = "\
  Folder access
  /tmp/scratch/proj

  Trust this folder? Codex can read, edit, and run files here, subject
  to your permission settings. Folder settings can run code
  automatically, even without a model request. Continue only if you
  trust these files. Your trust decision will be saved.

\u{203a} 1. Trust and continue
  2. Back to Agent Command Center

  enter continue \u{b7} esc back
";

    /// The same Codex at its first prompt, where the welcome list says "allowed".
    const CODEX_WELCOME: &str = "\
  >_ OpenAI Codex (v0.167.0)
     /tmp/scratch/proj

  To get started, describe a task or try one of these commands:

  /init - create an AGENTS.md file with instructions for Codex
  /status - show current session configuration
  /permissions - choose what Codex is allowed to do
  /model - choose what model and reasoning effort to use
  /review - review any changes and find issues

\u{203a} Ask Codex to do anything

  gpt-5.1-codex default \u{b7} /tmp/scratch/proj
  \u{2190} for agents \u{b7} ? for shortcuts               \u{26a0} 1 warning \u{b7} f2 to view
";

    /// Codex 0.167.0 asking to run a command outside its sandbox, 72 columns.
    const CODEX_APPROVAL_PROMPT: &str = "\
  >_ OpenAI Codex (v0.167.0)
     /tmp/scratch/proj

\u{203a} make a probe file

\u{2022} Running touch approval-probe.txt

  Would you like to run the following command?

  Environment: local

  Reason: Create the probe file outside the sandbox

  $ touch approval-probe.txt

\u{203a} 1. Yes, proceed (y)
  2. Yes, and don't ask again for commands that start with `touch
     approval-probe.txt` (p)
  3. No, and tell Codex what to do differently (esc)

  Press enter to confirm or esc to cancel
";

    /// Gemini CLI 0.67.0 opening an untrusted folder, 72 columns.
    const GEMINI_FOLDER_TRUST_PROMPT: &str = "\
 \u{259d}\u{259c}\u{2584}     Gemini CLI v0.67.0
   \u{259d}\u{259c}\u{2584}
  \u{2597}\u{259f}\u{2580}    Authenticated with gemini-api-key /auth
 \u{259d}\u{2580}

Tips for getting started:
1. Create GEMINI.md files to customize your interactions
2. /help for more information
3. Ask coding questions, edit code or run commands
4. Be specific for the best results

\u{2139} Skipping project agents due to untrusted folder. To enable, ensure
  that the project root is trusted.

 \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}
 \u{2502}                                                                    \u{2502}
 \u{2502} Do you trust the files in this folder?                             \u{2502}
 \u{2502}                                                                    \u{2502}
 \u{2502} Trusting a folder allows Gemini CLI to load its local              \u{2502}
 \u{2502} configurations, including custom commands, hooks, MCP servers,     \u{2502}
 \u{2502} agent skills, and settings. These configurations could execute     \u{2502}
 \u{2502} code on your behalf or change the behavior of the CLI.             \u{2502}
 \u{2502}                                                                    \u{2502}
 \u{2502}                                                                    \u{2502}
 \u{2502} \u{25cf} 1. Trust folder (proj)                                           \u{2502}
 \u{2502}   2. Trust parent folder (scratch)                                 \u{2502}
 \u{2502}   3. Don't trust                                                   \u{2502}
 \u{2502}                                                                    \u{2502}
 \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}
";

    /// The same Gemini, 100 columns, restarted into its composer under the answered dialog.
    const GEMINI_AFTER_TRUST: &str = "\
 \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}
 \u{2502}                                                                                                \u{2502}
 \u{2502} Do you trust the files in this folder?                                                         \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502} Trusting a folder allows Gemini CLI to load its local configurations, including custom         \u{2502}
 \u{2502} commands, hooks, MCP servers, agent skills, and settings. These configurations could execute   \u{2502}
 \u{2502} code on your behalf or change the behavior of the CLI.                                         \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502} \u{25cf} 1. Trust folder (proj)                                                                       \u{2502}
 \u{2502}   2. Trust parent folder (scratch)                                                             \u{2502}
 \u{2502}   3. Don't trust                                                                               \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}

 Gemini CLI is restarting to apply the trust changes...

 \u{259d}\u{259c}\u{2584}     Gemini CLI v0.67.0
   \u{259d}\u{259c}\u{2584}
  \u{2597}\u{259f}\u{2580}    Authenticated with gemini-api-key /auth
 \u{259d}\u{2580}

Tips for getting started:
1. Create GEMINI.md files to customize your interactions
2. /help for more information
3. Ask coding questions, edit code or run commands
4. Be specific for the best results

                                                                                    ? for shortcuts
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
 Shift+Tab to accept edits

 >   Type your message or @path/to/file

 workspace (/directory)                                 sandbox                              /model
 /tmp/scratch/proj                                  no sandbox                      gemini-2.5-pro
";

    /// Gemini CLI 0.67.0 confirming a shell command, 72 columns.
    const GEMINI_APPROVAL_PROMPT: &str = "\
 \u{259d}\u{259c}\u{2584}     Gemini CLI v0.67.0
   \u{259d}\u{259c}\u{2584}
  \u{2597}\u{259f}\u{2580}    Authenticated with gemini-api-key /auth
 \u{259d}\u{2580}

Tips for getting started:
1. Create GEMINI.md files to customize your interactions
2. /help for more information
3. Ask coding questions, edit code or run commands
4. Be specific for the best results

 > make a probe file

\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}
\u{2502} ? Shell  touch approval-probe.txt                                    \u{2502}
\u{2502} \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e} \u{2502}
\u{2502} \u{2502} touch approval-probe.txt                                         \u{2502} \u{2502}
\u{2502} \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f} \u{2502}
\u{2502} Allow execution of [Shell]?                                          \u{2502}
\u{2502}                                                                      \u{2502}
\u{2502} \u{25cf} 1. Allow once                                                      \u{2502}
\u{2502}   2. Allow for this session                                          \u{2502}
\u{2502}   3. No, suggest changes (esc)                                       \u{2502}
\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}
";

    /// A shell confirmation right after trusting, banner and tips hidden, 100 columns.
    const GEMINI_APPROVAL_AFTER_TRUST: &str = "\
\u{2139} Skipping project agents due to untrusted folder. To enable, ensure that the project root is
  trusted.

 \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}
 \u{2502}                                                                                                \u{2502}
 \u{2502} Do you trust the files in this folder?                                                         \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502} Trusting a folder allows Gemini CLI to load its local configurations, including custom         \u{2502}
 \u{2502} commands, hooks, MCP servers, agent skills, and settings. These configurations could execute   \u{2502}
 \u{2502} code on your behalf or change the behavior of the CLI.                                         \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2502} \u{25cf} 1. Trust folder (proj)                                                                       \u{2502}
 \u{2502}   2. Trust parent folder (scratch)                                                             \u{2502}
 \u{2502}   3. Don't trust                                                                               \u{2502}
 \u{2502}                                                                                                \u{2502}
 \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}

 Gemini CLI is restarting to apply the trust changes...

 > make a probe file

\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}
\u{2502} ? Shell  touch approval-probe.txt                                                                \u{2502}
\u{2502} \u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e} \u{2502}
\u{2502} \u{2502} touch approval-probe.txt                                                                     \u{2502} \u{2502}
\u{2502} \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f} \u{2502}
\u{2502} Allow execution of [Shell]?                                                                      \u{2502}
\u{2502}                                                                                                  \u{2502}
\u{2502} \u{25cf} 1. Allow once                                                                                  \u{2502}
\u{2502}   2. Allow for this session                                                                      \u{2502}
\u{2502}   3. No, suggest changes (esc)                                                                   \u{2502}
\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}
";

    #[test]
    fn codex_and_gemini_first_run_screens() {
        let detected = |agent: &str, content: &str| {
            let content = strip_ansi(content);
            let observation = Observation::new("", None, true);
            let d = super::super::detect::detect(agent, &content, &observation)
                .expect("agent has a manifest");
            (d.rule, d.status.unwrap_or(Status::Idle))
        };
        let codex_quoting = "\
\u{2022} The dialog reads: Trust this folder? Codex can read, edit, and run files
  here, subject to your permission settings.
  \u{203a} 1. Trust and continue
    2. Back to Agent Command Center

\u{2500} Worked for 12s \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}

\u{203a} Ask Codex to do anything

  gpt-5.1-codex default \u{b7} ~/proj
";
        let codex_quoting_bare =
            codex_quoting.replace("\u{203a} Ask Codex to do anything", "\u{203a}");
        let gemini_quoting = "\
\u{2726} The first-run dialog asks: Do you trust the files in this folder? It
  offers 1. Trust folder (proj), 2. Trust parent folder, 3. Don't trust.

                                                    ? for shortcuts
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
 >   Type your message or @path/to/file
";
        let gemini_quoting_wrapped = gemini_quoting.replace(
            "offers 1. Trust folder (proj),",
            "offers 1. Trust folder\n  (proj),",
        );
        let gemini_trust_unnumbered =
            GEMINI_FOLDER_TRUST_PROMPT.replace("1. Trust folder (", "Trust folder (");
        let gemini_after_trust_unnumbered =
            GEMINI_AFTER_TRUST.replace("1. Trust folder (", "Trust folder (");
        // A composer repeating the choice label must not stand in for the dialog's row.
        let composer = " >   Type your message or @path/to/file";
        let gemini_composer_repeats =
            GEMINI_AFTER_TRUST.replace(composer, " > explain 1. Trust folder (proj)");
        let gemini_composer_repeats_wrapped =
            GEMINI_AFTER_TRUST.replace(composer, " > explain 1. Trust folder\n   (proj)");
        // (agent, screen, deciding rule, status)
        let cases = [
            (
                "codex",
                CODEX_FOLDER_TRUST_PROMPT,
                "folder_trust_prompt",
                Status::Waiting,
            ),
            (
                "codex",
                CODEX_APPROVAL_PROMPT,
                "numbered_choice_prompt",
                Status::Waiting,
            ),
            ("codex", CODEX_WELCOME, "no_rule", Status::Idle),
            (
                "codex",
                codex_quoting,
                "completed_turn_prompt",
                Status::Idle,
            ),
            (
                "codex",
                codex_quoting_bare.as_str(),
                "no_rule",
                Status::Idle,
            ),
            (
                "gemini",
                GEMINI_FOLDER_TRUST_PROMPT,
                "folder_trust_prompt",
                Status::Waiting,
            ),
            (
                "gemini",
                GEMINI_APPROVAL_PROMPT,
                "approval_choice",
                Status::Waiting,
            ),
            (
                "gemini",
                GEMINI_APPROVAL_AFTER_TRUST,
                "approval_choice",
                Status::Waiting,
            ),
            ("gemini", GEMINI_AFTER_TRUST, "no_rule", Status::Idle),
            ("gemini", gemini_quoting, "no_rule", Status::Idle),
            (
                "gemini",
                gemini_quoting_wrapped.as_str(),
                "no_rule",
                Status::Idle,
            ),
            (
                "gemini",
                gemini_trust_unnumbered.as_str(),
                "folder_trust_prompt",
                Status::Waiting,
            ),
            (
                "gemini",
                gemini_after_trust_unnumbered.as_str(),
                "no_rule",
                Status::Idle,
            ),
            (
                "gemini",
                gemini_composer_repeats.as_str(),
                "no_rule",
                Status::Idle,
            ),
            (
                "gemini",
                gemini_composer_repeats_wrapped.as_str(),
                "no_rule",
                Status::Idle,
            ),
        ];
        for (agent, screen, rule, status) in cases {
            assert_eq!(detected(agent, screen), (rule, status), "{agent}: {screen}");
        }
        // Codex's approval dialog is decided by its menu, but its approval rule still holds.
        assert!(super::super::detect::rule_matches(
            "codex",
            "approval_prompt",
            &strip_ansi(CODEX_APPROVAL_PROMPT),
            "",
            None
        ));
    }

    #[test]
    fn approval_prompt_ignores_allow_and_approve_in_prose() {
        let prose = "\
The flag allows three retries, and the reviewer approved the plan.
Writes are allowed once the lock is released.
The policy will allow once the lock is released, and admins allow always.
Allow once the lock is released.
Allow once
\u{203a} Allow always
> Allow once
\u{276f} Allow always
";
        for agent in [
            "antigravity",
            "claude",
            "codex",
            "copilot",
            "droid",
            "gemini",
            "qwen",
        ] {
            for rule in ["approval_prompt", "approval_choice"] {
                assert!(
                    !super::super::detect::rule_matches(agent, rule, prose, "", None),
                    "{agent} {rule}"
                );
            }
        }
        let droid_dialog = "Command to approve\n  ls -la\n\n\u{276f} Yes, allow\n  \
            Yes, and always allow low\n  No, cancel\n\n\u{2191}\u{2193} navigate \u{b7} \
            Enter select \u{b7} Esc cancel";
        for (screen, want) in [
            (droid_dialog, true),
            ("Pick Yes, allow to run it, or No, cancel to stop.", false),
            (
                "Yes, allow it only after review\nNo, cancel the job if it hangs",
                false,
            ),
        ] {
            assert_eq!(
                super::super::detect::rule_matches("droid", "permission_choice", screen, "", None),
                want,
                "{screen}"
            );
        }
        let prompt_above_dialog =
            format!(" > summarize the readme\n\n{GEMINI_FOLDER_TRUST_PROMPT}");
        let d = super::super::detect::detect(
            "gemini",
            &prompt_above_dialog,
            &Observation::new("", None, true),
        )
        .expect("gemini has a manifest");
        assert_eq!(
            (d.rule, d.status),
            ("folder_trust_prompt", Some(Status::Waiting))
        );
    }

    #[test]
    fn claude_prose_carrying_a_numbered_list_is_not_waiting() {
        let cases = [
            "\
 Tensions I'd want us to discuss, not resolve by menu:
 1. What does deterministic bind? The arc's step gates what runs may launch.
 2. Whether product survives as a word.
 3. What's left of lane the tool under this shape.
 Where do you want to dig, the delta policy or the teeth question?
 \u{2733} Puttering\u{2026} (26s \u{b7} thinking more with high effort)",
            "\
\u{25cf} The menu it showed was:
> 1. Yes
> 2. No
\u{25cf} Do you want to proceed with that reading?
 \u{273b} Working\u{2026} (12s \u{b7} \u{2193} 431 tokens)
   esc to interrupt
",
            "\
  Do you want to proceed?
  \u{203a} 1. Yes
    2. No
\u{2736} Herding\u{2026} (53s \u{b7} \u{2193} 7.0k tokens)",
            "\
 The tool's permission menu offers:
 1. Allow once
 2. Allow always
 3. Deny
 \u{2733} Puttering\u{2026} (26s \u{b7} thinking more with high effort)",
        ];
        for content in cases {
            assert!(
                claude_rule_matches("active_spinner", content),
                "fixture must carry a live spinner, or it proves nothing about the ranking",
            );
            assert_eq!(detect_claude_status(content), Status::Running, "{content}");
        }
    }

    #[test]
    fn claude_setup_screens_are_not_its_prompt() {
        let box_ = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}";
        let boxed = |above: &str, typed: &str| {
            format!("{above}\n{box_}\n\u{276f} {typed}\n{box_}\n  ? for shortcuts")
        };
        let quoted =
            "\u{25cf} First run: Select login method: comes next, then Press Enter to continue.";
        let question = "Do you want to proceed?\n  \u{276f} 1. Yes\n    2. No\n\n  Esc to cancel";
        let pasted = boxed("", "why does this fail?\n  \u{276f} npm test");
        // (screen, deciding rule, status)
        let cases = [
            (
                CLAUDE_THEME_SETUP.to_string(),
                "setup_screen",
                Status::Waiting,
            ),
            (
                CLAUDE_LOGIN_SETUP.to_string(),
                "setup_screen",
                Status::Waiting,
            ),
            (
                CLAUDE_SECURITY_NOTES.to_string(),
                "setup_screen",
                Status::Waiting,
            ),
            (
                CLAUDE_BYPASS_WARNING.to_string(),
                "setup_screen",
                Status::Waiting,
            ),
            (
                CLAUDE_FOLDER_TRUST_UNNUMBERED.to_string(),
                "folder_trust_prompt",
                Status::Waiting,
            ),
            (
                CLAUDE_FOLDER_TRUST_PROMPT.to_string(),
                "folder_trust_prompt",
                Status::Waiting,
            ),
            // Text below a live menu with `1.` or `\u{276f}` inside is not a new dialog.
            (
                format!("{CLAUDE_LOGIN_SETUP}\n claude v2.1.349 \u{b7} $1.23\n"),
                "setup_screen",
                Status::Waiting,
            ),
            // A stale menu above the live one: the live heading decides.
            (
                format!("{CLAUDE_LOGIN_SETUP}\n\u{276f} /login\n{box_}\n{CLAUDE_LOGIN_SETUP}"),
                "setup_screen",
                Status::Waiting,
            ),
            // The submitted command stays at column 0 above its menu.
            (
                format!("\u{276f} /login\n{box_}\n{CLAUDE_LOGIN_SETUP}"),
                "setup_screen",
                Status::Waiting,
            ),
            (
                CLAUDE_LOGIN_SETUP
                    .replace("\u{276f} 1.", "  1.")
                    .replace("  2.", "\u{276f} 2."),
                "setup_screen",
                Status::Waiting,
            ),
            (question.to_string(), "approval_prompt", Status::Waiting),
            (CLAUDE_CONFIG_PICKER.to_string(), "no_rule", Status::Idle),
            // A whole login menu left in the capture above a later picker.
            (
                format!("{CLAUDE_LOGIN_SETUP}\n{CLAUDE_CONFIG_PICKER}"),
                "no_rule",
                Status::Idle,
            ),
            (
                format!("{CLAUDE_BYPASS_WARNING}\n{CLAUDE_CONFIG_PICKER}"),
                "no_rule",
                Status::Idle,
            ),
            (
                format!("{quoted}\n{CLAUDE_CONFIG_PICKER}"),
                "no_rule",
                Status::Idle,
            ),
            (boxed(quoted, ""), "ready_prompt", Status::Idle),
            (
                boxed(quoted, "half typed, enter to continue"),
                "live_prompt_box",
                Status::Idle,
            ),
            (
                boxed("", &format!("why does it stop here?\n{CLAUDE_LOGIN_SETUP}")),
                "live_prompt_box",
                Status::Idle,
            ),
            (pasted.clone(), "live_prompt_box", Status::Idle),
        ];
        for (screen, rule, status) in cases {
            assert_eq!(claude_rule(&screen), rule, "{screen}");
            assert_eq!(detect_claude_status(&screen), status, "{screen}");
        }
        // A menu left above another numbered picker is not the active dialog.
        for picked in ["\u{276f} 1. Foo\n   2. Bar", "1. Foo\n \u{276f} 2. Bar"] {
            let stale_menu = format!("{CLAUDE_LOGIN_SETUP}\n Pick one\n {picked}\n");
            assert_ne!(claude_rule(&stale_menu), "setup_screen", "{stale_menu}");
            assert_ne!(
                detect_claude_status(&stale_menu),
                Status::Waiting,
                "{stale_menu}"
            );
        }
        assert_hook_all("claude", stale_wait(), Status::Idle, &[&pasted]);
    }

    #[test]
    fn claude_assistant_quoting_the_trust_option_is_not_waiting() {
        assert!(
            claude_rule_matches("active_spinner", CLAUDE_ASSISTANT_QUOTING_THE_TRUST_OPTION),
            "fixture must carry a live spinner",
        );
        assert!(
            claude_rule_matches(
                "live_token_counter",
                CLAUDE_ASSISTANT_QUOTING_THE_TRUST_OPTION
            ),
            "fixture must carry a live token counter",
        );
        assert_eq!(
            detect_claude_status(CLAUDE_ASSISTANT_QUOTING_THE_TRUST_OPTION),
            Status::Running
        );
    }

    const CLAUDE_FOLDER_TRUST_PROMPT_WRAPPED: &str = "\
 Accessing workspace:
 /tmp/scratch/exp
 Quick safety check: Is this a project you created or one you
 trust? (Like your own code, a well-known open source project,
 or work from your team). If not, take a moment to review what's
 in this folder first.
 Claude Code'll be able to read, edit, and execute files here.
 Security guide
 \u{276f} 1. Yes, I trust this folder
   2. No, exit
";

    const CLAUDE_FOLDER_TRUST_PROMPT_NARROW: &str = "\
 Quick safety
 check: Is this a
 project you
 created or one
 you trust? (Like
 your own code, a
 well-known open
 source project.)
 \u{276f} 1. Yes, I trust
   this folder
   2. No, exit
";

    #[test]
    fn test_claude_deciding_rule_names_the_evidence() {
        let running = "\
● Sure, let me look at that.\n\
✶ Working… (4s · ↓ 88 tokens)\n\
  esc to interrupt\n";
        for rule in ["active_spinner", "live_token_counter", "interrupt_hint"] {
            assert!(claude_rule_matches(rule, running), "{rule}");
        }
        assert_eq!(
            detect_via_manifest("claude", running, "", None),
            Status::Running
        );

        let parked = "\
✻ Worked for 1m 52s\n\
❯\n\
  ? for shortcuts\n";
        assert_eq!(claude_rule(parked), "completed_turn");

        let typed = "\
✻ Worked for 1m 52s\n\
❯ half-typed next prompt\n\
  ? for shortcuts\n";
        assert_eq!(claude_rule(typed), "completed_turn");

        assert_eq!(claude_rule("   \n  \n"), "no_rule");
        assert_eq!(claude_rule("plain prose only"), "no_rule");
    }

    #[test]
    fn test_waiting_hook_claude_survives_question_scrolled_out_of_window() {
        let question = "  Which approach do you prefer?\n\
❯ 1. First\n    2. Second\n\n\
  Enter to select · ↑/↓ to navigate · Esc to cancel\n";
        let noise: String = (0..31).map(|i| format!("notification {i}\n")).collect();
        let fresh = hook(Status::Waiting, secs(1));
        for hook in [fresh, stale_wait()] {
            assert_eq!(
                detect_via_manifest("claude", &format!("{question}{noise}"), "", hook),
                Status::Waiting
            );
            assert_eq!(
                detect_via_manifest(
                    "claude",
                    &format!("{question}{noise}"),
                    "\u{2733} Claude Code",
                    hook
                ),
                Status::Waiting
            );
            assert_eq!(
                detect_via_manifest(
                    "claude",
                    &format!("{noise}❯ half-typed follow-up"),
                    "",
                    hook
                ),
                Status::Idle
            );
        }
    }

    /// A stale waiting hook survives only while its prompt is still on screen.
    #[test]
    fn stale_waiting_hook_cleared_and_kept_per_agent() {
        let cursor_prompt = "Run this command?\n\n> Allow this command\n  Deny\n\n\
enter to select · esc to cancel";
        for (agent, cleared, kept) in [
            (
                "codex",
                "file saved",
                "\u{25cf} 1. Allow once\n  2. Allow always",
            ),
            ("cursor", "→ add a follow-up", cursor_prompt),
            (
                "qwen",
                "random output text",
                "Allow execution of: 'ls'?\n\u{25cf} 1. Yes, allow once",
            ),
            (
                "gemini",
                "file saved",
                "\u{25cf} 1. Allow once\n  2. Allow always",
            ),
        ] {
            assert_hook_all(agent, stale_wait(), Status::Idle, &[cleared]);
            assert_hook_all(agent, stale_wait(), Status::Waiting, &[kept]);
        }
    }

    #[test]
    fn test_claude_background_wait_only_counts_in_the_status_slot() {
        let stale = "\
● Agent(Review PR #484)\n\
  ⎿  Backgrounded agent (↓ to manage · ctrl+o to expand)\n\
✻ Waiting for 1 background agent to finish\n\
● The review came back clean. Summary of what it found:\n\
  PR #484 is green across all checks and ready for your call on merging.\n\
✻ Crunched for 10m 12s\n\
                                              new task? /clear to save 131.6k tokens\n\
──────────────────────────────\n\
❯ merge it\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #484 · ← for agents";
        assert_eq!(
            detect_status_from_content_in("", stale, "claude"),
            Status::Idle
        );
        assert_eq!(detect_claude_status(stale), Status::Idle);
        assert_eq!(
            detect_via_manifest("claude", stale, "", hook(Status::Running, secs(300))),
            Status::Idle
        );
        assert_eq!(
            detect_via_manifest("claude", stale, "", hook(Status::Idle, None)),
            Status::Idle
        );
        let live = "\
● Agent(Review PR #484)\n\
  ⎿  Backgrounded agent (↓ to manage · ctrl+o to expand)\n\
✻ Waiting for 1 background agent to finish\n\
──────────────────────────────\n\
❯ merge it\n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #484 · ← for agents";
        assert_eq!(
            detect_via_manifest("claude", live, "", hook(Status::Idle, None)),
            Status::Running
        );
        for footer in [
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
            "  ⏸ manual mode on · ? for shortcuts · ← for agents",
        ] {
            let no_prompt_line = format!(
                "● Agent(Review PR #484)\n\
✻ Waiting for 1 background agent to finish\n\
──────────────────────────────\n\
{footer}"
            );
            assert_eq!(
                detect_via_manifest("claude", &no_prompt_line, "", hook(Status::Idle, None)),
                Status::Running,
                "footer: {footer}"
            );
        }
    }

    #[test]
    fn test_claude_line_is_background_wait_variants() {
        assert!(claude_rule_matches(
            "background_agent_wait",
            "✻ Waiting for 1 background agent to finish"
        ));
        assert!(claude_rule_matches(
            "background_agent_wait",
            "✶ Waiting for 2 background agents to finish"
        ));
        assert!(claude_rule_matches(
            "background_agent_wait",
            "  · Waiting for 12 background agents to finish"
        ));
        assert!(!claude_rule_matches(
            "background_agent_wait",
            "Waiting for 1 background agent to finish"
        ));
        assert!(!claude_rule_matches(
            "background_agent_wait",
            "● Waiting for background agent results"
        ));
        assert!(!claude_rule_matches(
            "background_agent_wait",
            "* Waiting for 2 background agents to finish before merging"
        ));
        assert!(!claude_rule_matches("background_agent_wait", ""));
    }

    #[test]
    fn test_claude_completed_turn_rule() {
        assert!(claude_rule_matches("completed_turn", "✻ Cooked for 49s"));
        assert!(claude_rule_matches(
            "completed_turn",
            "✻ Baked for 10s · 1 shell still running"
        ));
        assert!(claude_rule_matches("completed_turn", "✻ Worked for 1m 52s"));
        assert!(!claude_rule_matches(
            "completed_turn",
            "· Undulating… (14s · ↓ 144 tokens)"
        ));
        assert!(!claude_rule_matches(
            "completed_turn",
            "✻ Waiting for 1 background agent to finish"
        ));
        assert!(!claude_rule_matches("completed_turn", "Worked for 1m 52s"));
        assert!(!claude_rule_matches("completed_turn", ""));
        assert!(!claude_rule_matches(
            "completed_turn",
            "* Thanks for 2 examples"
        ));
        assert!(!claude_rule_matches(
            "completed_turn",
            "* Tested for 3 edge cases in the parser"
        ));
        assert!(!claude_rule_matches(
            "completed_turn",
            "● Asked for permission twice"
        ));
    }

    #[test]
    fn test_claude_background_work_outlives_the_turn() {
        let parked = "✻ Cooked for 1m 58s\n❯ \n";
        let footer =
            |tail: &str| format!("{parked}  ⏵⏵ auto mode on (shift+tab to cycle) · PR #3600{tail}");

        let with_shells = footer(" · 5 shells · ← for agents");
        assert_eq!(
            detect_via_manifest("claude", &with_shells, "", None),
            Status::Idle
        );
        assert_eq!(claude_rule(&with_shells), "completed_turn");
        let live = format!("✻ Brewing… (17s · esc to interrupt)\n{with_shells}");
        assert_eq!(
            detect_via_manifest("claude", &live, "", None),
            Status::Running
        );

        let mcp = format!("{parked}✻ Ran 3 tools · 2 MCP tasks still running\n");
        assert!(claude_rule_matches("background_mcp_task", &mcp));
        assert_eq!(
            detect_via_manifest("claude", &mcp, "", None),
            Status::Running
        );

        let quoted = format!("{mcp}Do you want to proceed?\n❯ 1. Yes\n  2. No\n");
        assert!(!claude_rule_matches("background_mcp_task", &quoted));

        let boxed = |status: &str| {
            format!(
                "{status}\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ bypass permissions on · PR #444 · 1 monitor · ← for agents · ↓ to manage"
            )
        };
        // The `Stop` hook writes idle whatever is still running.
        let idle_hook = || hook(Status::Idle, None);
        for status in [
            "✻ Sautéed for 39s · 1 monitor still running",
            "✻ Worked for 2m 3s · 2 monitors still running",
        ] {
            let pane = boxed(status);
            assert!(claude_rule_matches("background_monitor", &pane), "{pane}");
            assert_eq!(
                detect_via_manifest("claude", &pane, "", idle_hook()),
                Status::Running,
                "{pane}"
            );
        }
        let stale =
            boxed("✻ Sautéed for 39s · 1 monitor still running\n  monitor fired\n✻ Worked for 12s");
        assert!(!claude_rule_matches("background_monitor", &stale));
        assert_eq!(
            detect_via_manifest("claude", &stale, "", idle_hook()),
            Status::Idle
        );
    }

    #[test]
    fn test_claude_background_work_survives_focus_mode_suffix() {
        for (rule, status) in [
            (
                "background_agent_wait",
                "✻ Waiting for 1 background agent to finish",
            ),
            (
                "background_monitor",
                "✻ Sautéed for 39s · 1 monitor still running",
            ),
            (
                "background_mcp_task",
                "✻ Ran 3 tools · 2 MCP tasks still running",
            ),
        ] {
            for suffix in [
                " · 1 message hidden (/focus to show)",
                " · 3 messages hidden (/focus to show)",
            ] {
                let pane = format!(
                    "{status}{suffix}\n\
──────────────────────────────\n\
❯ \n\
──────────────────────────────\n\
  ⏵⏵ auto mode on (shift+tab to cycle) · ↓ to manage"
                );
                assert!(claude_rule_matches(rule, &pane), "{rule}: {pane}");
                assert_eq!(
                    detect_via_manifest("claude", &pane, "", hook(Status::Idle, None)),
                    Status::Running,
                    "{rule}: {pane}"
                );
            }
        }
    }

    #[test]
    fn test_claude_stuck_running_pane_recovers() {
        let pane = "\
✻ Cooked for 1m 58s · done 7:17 PM\n\
                    ✔ Update installed · Restart to update\n\
────────────────────────────────────────────────────────────\n\
❯ a half-typed follow-up\n\
────────────────────────────────────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for a…";
        assert!(
            claude_rule_matches("completed_turn", pane),
            "the update banner must be skipped as chrome"
        );
        assert_eq!(
            detect_via_manifest("claude", pane, "", hook(Status::Running, secs(1))),
            Status::Running
        );
        for age in [30, 120, 7200] {
            assert_eq!(
                detect_via_manifest(
                    "claude",
                    pane,
                    "",
                    hook(Status::Running, Some(std::time::Duration::from_secs(age)))
                ),
                Status::Idle,
                "age {age}s"
            );
        }
        let resumed = "\
✢ Precipitating… (11m 14s · ↓ 25.1k tokens)\n\
                    ✔ Update installed · Restart to update\n\
────────────────────────────────────────────────────────────\n\
❯ \n\
────────────────────────────────────────────────────────────\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc to …";
        assert_eq!(
            detect_via_manifest("claude", resumed, "", None),
            Status::Running
        );
    }

    #[test]
    fn test_claude_typed_prompt_is_not_evidence() {
        let stale = hook(Status::Running, secs(120));
        let box_ = "──────────────────────────────";

        let streaming =
            format!("  prose still being generated\n{box_}\n❯ half-typed next prompt\n{box_}");
        assert_eq!(
            detect_via_manifest("claude", &streaming, "", stale),
            Status::Running
        );
        assert_eq!(
            detect_via_manifest("claude", &streaming, "⠹ Working", None),
            Status::Running
        );

        let parked = format!("✻ Cooked for 49s\n{box_}\n❯ half-typed next prompt\n{box_}");
        assert_eq!(
            detect_via_manifest("claude", &parked, "", stale),
            Status::Idle
        );

        for line in ["❯ Allow once", "❯ 1. Allow once"] {
            let draft = format!("✻ Cooked for 49s\n{box_}\n{line}\n{box_}");
            assert_eq!(
                detect_via_manifest("claude", &draft, "", stale),
                Status::Idle,
                "{line}"
            );
        }

        let interrupted = "\
⎿  Interrupted · What should Claude do instead?\n\
❯ half-typed next prompt\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)";
        assert_eq!(
            detect_via_manifest("claude", interrupted, "", stale),
            Status::Idle
        );

        let bare = "  some prose\n❯ \n  ⏵⏵ bypass permissions on (shift+tab to cycle)";
        assert_eq!(detect_via_manifest("claude", bare, "", stale), Status::Idle);

        let menu = "\
Do you want to proceed?\n\
❯ 1. Yes\n\
  2. No\n\
  ⏸ plan mode on (shift+tab to cycle)";
        assert_eq!(
            detect_via_manifest("claude", menu, "", stale),
            Status::Waiting
        );

        let running =
            format!("✽ Crunching… (19s · ↓ 166 tokens)\n{box_}\n❯ half-typed next prompt\n{box_}");
        assert_eq!(
            detect_via_manifest("claude", &running, "", stale),
            Status::Running
        );
    }

    #[test]
    fn test_claude_mode_footer_is_chrome_not_evidence() {
        let stale = hook(Status::Running, secs(120));
        for footer in [
            "  ⏵⏵ accept edits on (shift+tab to cycle) · ← for agents",
            "  ⏸ plan mode on (shift+tab to cycle) · ← for agents",
            "  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
            "  ⏸ manual mode on · ? for shortcuts · ← for agents",
            "  ⏵⏵ bypass permissions on · PR #444 · 1 monitor · ← for agents · ↓ to manage",
        ] {
            let pane = format!("✻ Churned for 10s\n❯ ghost suggestion text\n{footer}");
            assert!(
                claude_rule_matches("completed_turn", &pane),
                "footer must be skipped as chrome: {footer}"
            );
            assert_eq!(
                detect_via_manifest("claude", &pane, "", stale),
                Status::Idle,
                "{footer}"
            );
        }

        let echoed = "\
✻ Churned for 10s\n\
+  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n\
❯ ghost suggestion text";
        assert!(!claude_rule_matches("completed_turn", echoed));
        assert_eq!(
            detect_via_manifest("claude", echoed, "", stale),
            Status::Running
        );

        let running = "\
✻ Churned for 10s\n\
❯ ghost suggestion text\n\
  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt · ← for agents";
        assert_eq!(
            detect_via_manifest("claude", running, "", stale),
            Status::Running
        );
    }

    #[test]
    fn test_detect_vibe_status_running() {
        assert_eq!(detect_vibe_status("processing ⠋"), Status::Running);
        assert_eq!(detect_vibe_status("⠹"), Status::Running);

        assert_eq!(detect_vibe_status("Running bash"), Status::Running);
        assert_eq!(detect_vibe_status("Reading file"), Status::Running);
        assert_eq!(detect_vibe_status("Writing changes"), Status::Running);
        assert_eq!(detect_vibe_status("Generating code"), Status::Running);

        let vertical = "R\nu\nn\nn\ni\nn\ng";
        assert_eq!(detect_vibe_status(vertical), Status::Running);
        assert!(vibe_rule_matches("activity_word", vertical));
        assert!(!vibe_rule_matches("spinner", vertical));
        assert!(!vibe_rule_matches("trailing_ellipsis", vertical));

        let glued = "finished a long run\nning total of 3 files";
        assert_eq!(detect_vibe_status(glued), Status::Idle);
        assert!(!vibe_rule_matches("activity_word", glued));

        let split = "R\nu\nn\n\nn\ni\nn\ng";
        assert_eq!(detect_vibe_status(split), Status::Idle);
        assert!(!vibe_rule_matches("activity_word", split));

        assert_eq!(detect_vibe_status("Working…"), Status::Running);
        assert_eq!(detect_vibe_status("Loading..."), Status::Running);
    }

    #[test]
    fn vibe_captured_screens_separate_parked_from_working() {
        const LOGO_3: &str = " ⢠⢢    ⡠⡀⡠⡀   Mistral Vibe v3.1.0\n \
                              ⢸⢸⣀⡔⢉⢑⠇⠨⡠⢇   mock[off]\n \
                              ⠈⠒⠒⠣⠤⠵⠭⠭⠯⠇   Type /help for more information\n";
        const LOGO_2: &str = "  ⡠⣒⠄  ⡔⢄⠔⡄\n \
                              ⢸⠸⣀⡔⢉⠱⣃⡢⣂⡣\n  \
                              ⠉⠒⠣⠤⠵⠤⠬⠮⠆\n\
                              Mistral Vibe v2.26.1 · mock[off] · unified harness\n";
        const TURN: &str = "> run the tests\n──────────\n  Reading and writing finished.\n";
        const INPUT: &str = "─── mock[off] · accept edits ─\n>\n──────────\n\
                             …/data-processing ⧉       ctx ▁ 0%\n";
        const DRAFT: &str = "──────────\n> keep reading\n──────────\n\
                             …/proj ⧉       ctx ▁ 0%\n";
        const APPROVAL: &str = "■ Running sleep 12\n\
                                ⠤⡄ Running command… (0s Esc/Ctrl+C to interrupt)\n\
                                ┌──────────┐\n\
                                │ Permission for the file_system.bash tool\n\
                                │   1. Allow once\n\
                                │   4. Deny\n\
                                │ ↑↓/jk navigate  Enter select  Esc reject\n\
                                └──────────┘\n";

        let cases = [
            (format!("{LOGO_3}{INPUT}"), Status::Idle),
            (format!("{LOGO_2}{INPUT}"), Status::Idle),
            (format!("{LOGO_3}{TURN}{INPUT}"), Status::Idle),
            (format!("{TURN}{INPUT}"), Status::Idle),
            (format!("{LOGO_3}{DRAFT}"), Status::Idle),
            (
                "  Reading it.\n──────────\n! ls\n──────────\n".into(),
                Status::Idle,
            ),
            (
                "  Reading it.\n──────────\n/ hel\n──────────\n".into(),
                Status::Idle,
            ),
            (
                format!("{LOGO_3}⠒⠂ Generating… (3s Esc/Ctrl+C to interrupt)\n{INPUT}"),
                Status::Running,
            ),
            (
                format!("{LOGO_3}⠋  Generating… (4s Esc/Ctrl+C to i\n{INPUT}"),
                Status::Running,
            ),
            (
                format!("{LOGO_2}{TURN} ⣠ Generating… (4s Esc/Ctrl+C to interrupt)\n{INPUT}"),
                Status::Running,
            ),
            (format!("{LOGO_3}{APPROVAL}"), Status::Waiting),
        ];
        for (pane, expected) in cases {
            assert_eq!(detect_vibe_status(&pane), expected, "{pane}");
        }
    }

    const PI_RUNNING_PANE: &str = "\
Twelve is a dozen.\n\
⠏ Working...\n\
────────────────────────────────────────\n\
────────────────────────────────────────\n\
/tmp\n\
0.0%/272k (auto)                    gpt-5.5 • medium\n";

    const PI_FINISHED_PANE_WITH_ACTIVITY_PROSE: &str = "\
I'll launch an aoe session to fix #443.\n\
The agent is now working on #443, extending the SSRF gate to the write path.\n\
You can monitor progress with aoe session logs.\n\
────────────────────────────────────────\n\
\n\
────────────────────────────────────────\n\
/Users/nbrake/scm/otari-workspace/otari-worktrees/orchestrator\n\
↑45k ↓11k $0.009 9.6%/500k (auto)                    gpt-5.5 • medium\n";

    const OMO_DEEP_FOOTER_BUSY_PANE: &str = "\
Eval suite streaming results to the report.\n\
• Running eval (3m 19s • esc to interrupt)\n\
Tip: Set thinkingBudgets in settings.json to choose which models think.\n\
↳ Want the full story on any tip? Ask about it in chat.\n\
────────────────────────────────────────\n\
❯\n\
────────────────────────────────────────\n\
~ • CH93.4% • $2.870 • 115K/1M (11.5%) (auto)      claude-opus-4-6:xhigh\n\
(😺 OmO Native) Pursuing goal (1m) mem:12k/200k\n";

    const OMO_DEEP_FOOTER_PARKED_PANE: &str = "\
Working through the eval matrix, results streaming to the report ⠋\n\
Tip: Set thinkingBudgets in settings.json to choose which models think.\n\
↳ Want the full story on any tip? Ask about it in chat.\n\
────────────────────────────────────────\n\
❯\n\
────────────────────────────────────────\n\
~ • CH93.4% • $2.870 • 115K/1M (11.5%) (auto)      claude-opus-4-6:xhigh\n\
(😺 OmO Native) Pursuing goal (1m) mem:12k/200k\n";

    const PI_PROSE_RULES_WITHOUT_BOX_PANE: &str = "\
Two horizontal rules in this response, and the input box is off-capture.\n\
Here is the first section of the answer.\n\
You can press esc to interrupt at any time.\n\
────────────────────────────────────────\n\
Second section of the answer.\n\
More prose in the second section.\n\
Still more prose in the second section.\n\
────────────────────────────────────────\n\
Closing prose line.\n\
Final prose line.\n";

    fn pane_with_line_at_depth(line: &str, depth: usize) -> String {
        let filler = "Footer filler line.\n".repeat(depth.saturating_sub(1));
        format!("{line}\n{filler}")
    }

    fn boxed_pane_with_line_at_depth(line: &str, depth: usize) -> String {
        let mut lines = vec![line.to_string()];
        for _ in 0..depth.saturating_sub(5) {
            lines.push("Footer filler line.".to_string());
        }
        lines.push("────────────────────────────────────────".to_string());
        lines.push("────────────────────────────────────────".to_string());
        lines.push("/tmp/proj".to_string());
        lines.push("0.0%/272k (auto)      gpt-5.5 • medium".to_string());
        lines.join("\n")
    }

    #[test]
    fn test_detect_pi_status_window_bounds() {
        let quote_line = "You can press esc to interrupt at any time.";
        let cases = [
            (
                "footer: spinner at position 6, the last line it reaches",
                pane_with_line_at_depth("⠋ Working...", 6),
                Status::Running,
            ),
            (
                "footer: activity prose at position 7, past the footer",
                pane_with_line_at_depth("Working through the eval matrix.", 7),
                Status::Idle,
            ),
            (
                "hint: derivative busy line three lines above the box rule",
                OMO_DEEP_FOOTER_BUSY_PANE.to_string(),
                Status::Running,
            ),
            (
                "hint: parked frame without the busy line",
                OMO_DEEP_FOOTER_PARKED_PANE.to_string(),
                Status::Idle,
            ),
            (
                "hint: quoted hint at position 8, past the anchored band",
                boxed_pane_with_line_at_depth(quote_line, 8),
                Status::Idle,
            ),
            (
                "hint: quoted hint at position 10, past the anchored band",
                boxed_pane_with_line_at_depth(quote_line, 10),
                Status::Idle,
            ),
            (
                "hint: quoted hint at position 11, past the anchored band",
                boxed_pane_with_line_at_depth(quote_line, 11),
                Status::Idle,
            ),
            (
                "hint: quoted hint at position 7 is the accepted residual",
                boxed_pane_with_line_at_depth(quote_line, 7),
                Status::Running,
            ),
            (
                "hint: prose rules with the box off-capture stay bounded",
                PI_PROSE_RULES_WITHOUT_BOX_PANE.to_string(),
                Status::Idle,
            ),
            (
                "hint: bare hint line falls back to the footer when no box",
                "processing request\nesc to interrupt".to_string(),
                Status::Running,
            ),
        ];
        for (desc, pane, expected) in &cases {
            assert_eq!(detect_pi_status(pane), *expected, "{desc}");
        }
    }

    const MINIMAL_COMPOSER_BOX: &str = "╭── π  > GPT-5.6 Sol ─╮\n╰─                   ─╯";

    const OMP_PARKED_AT_COMPOSER_REPRO: &str = "\
 ※ recap: Goal was a simple probe: replied OK and ran echo, which returned rca-probe-42 successfully.

╭── π  > ⬢ Ox Alpha · ◉ max > 🗑 …of-empires-dev/scratch/4d9eb39378df4f4e ▶───2%───────────────────┃──────────1M─◀ Reply with OK ──╮
╰─                                                                                                                                                                                      ─╯";

    #[test]
    fn test_detect_omp_status_idle_at_composer_box() {
        let cases = [
            ("bare box", MINIMAL_COMPOSER_BOX.to_string()),
            ("turn finished", format!("OK\n{MINIMAL_COMPOSER_BOX}")),
            (
                "stale loader ignored",
                format!("⠋ Working… ⟦esc⟧\nCompleted response.\nAdditional output.\nOK\n{MINIMAL_COMPOSER_BOX}"),
            ),
            (
                "loader pushed past footer",
                format!("⠋ Working… ⟦esc⟧\nOK\n{MINIMAL_COMPOSER_BOX}"),
            ),
            ("repro snapshot", OMP_PARKED_AT_COMPOSER_REPRO.to_string()),
        ];
        for (name, pane) in &cases {
            assert_eq!(detect_omp_status(pane), Status::Idle, "case: {name}");
        }

        let detection = crate::tmux::detect::detect(
            "omp",
            MINIMAL_COMPOSER_BOX,
            &Observation::new("", None, true),
        )
        .expect("omp manifest");
        assert_eq!(detection.status, Some(Status::Idle));
        assert!(!detection.visible);
    }

    const OMP_HISTORY_SEARCH: &str = "\
╭─ History ───────────────────────────╮
│                                    │
│ >                                  │
│                                    │
│ ❯ history probe beta           now │
│   history probe alpha          now │
│                                    │
│ ↑/↓ navigate · ⏎ select · ⎋ cancel │
│                                    │
╰────────────────────────────────────╯";

    #[test]
    fn omp_prompt_history_preserves_state_without_creating_a_request() {
        let empty = OMP_HISTORY_SEARCH.replace(
            "│ ❯ history probe beta           now │\n│   history probe alpha          now │",
            "│   ⓘ No history yet                 │",
        );
        let filtered = OMP_HISTORY_SEARCH
            .replace("│ > ", "│ > beta ")
            .replace("│   history probe alpha          now │\n", "");
        let no_matches = empty
            .replace("│ > ", "│ > missing ")
            .replace("No history yet", "No matching history");
        let wrapped = OMP_HISTORY_SEARCH.replace("⎋ cancel │", "⎋ │\n│ cancel │");
        let remapped = OMP_HISTORY_SEARCH.replace(
            "↑/↓ navigate · ⏎ select · ⎋ cancel",
            "Ctrl+K/Ctrl+J navigate · Enter select · Ctrl+C cancel",
        );
        for history in [
            OMP_HISTORY_SEARCH,
            &empty,
            &filtered,
            &no_matches,
            &wrapped,
            &remapped,
        ] {
            for preset in ["unicode", "ascii", "nerd"] {
                let pane = match preset {
                    "ascii" => history
                        .replace(['╭', '╮', '╰', '╯'], "+")
                        .replace('─', "-")
                        .replace('│', "|")
                        .replace('❯', ">")
                        .replace('ⓘ', "[i]")
                        .replace('·', "-")
                        .replace("↑/↓", "Up/Down")
                        .replace('⏎', "Enter")
                        .replace('⎋', "Esc"),
                    "nerd" => history
                        .replace('❯', "\u{f054}")
                        .replace('ⓘ', "\u{f129}")
                        .replace('⏎', "\u{f0311}")
                        .replace('⎋', "\u{f12b7}"),
                    _ => history.to_owned(),
                };
                for owned in [true, false] {
                    let detection = crate::tmux::detect::detect(
                        "omp",
                        &pane,
                        &Observation::new("", None, owned),
                    )
                    .unwrap();
                    assert_eq!(
                        detection.status,
                        if owned { None } else { Some(Status::Idle) },
                        "{preset}, owned={owned}: {pane}"
                    );
                }
            }
        }
        for keys in [
            "\u{f0636} ↑/↓ navigate · \u{f0311} select · \u{f12b7} cancel",
            "\u{f0636} ↑/\u{f0636} ↓ navigate · \u{f0311} select · \u{f12b7} cancel",
            "\u{f0636} │\n│ ↑/\u{f0636} │\n│ ↓ navigate · \u{f0311} select · \u{f12b7} cancel",
            "Ctrl+\u{f0636} ↑/Ctrl+\u{f0636} ↓ navigate · \u{f0311} select · \u{f12b7} cancel",
            "Ctrl+\u{f0636} │\n│ ↑/Ctrl+\u{f0636} │\n│ ↓ navigate · \u{f0311} select · \u{f12b7} cancel",
        ] {
            let pane = OMP_HISTORY_SEARCH
                .replace("↑/↓ navigate · ⏎ select · ⎋ cancel", keys)
                .replace('❯', "\u{f054}");
            for owned in [true, false] {
                assert_eq!(
                    crate::tmux::detect::detect("omp", &pane, &Observation::new("", None, owned))
                        .unwrap()
                        .status,
                    if owned { None } else { Some(Status::Idle) },
                    "{keys}, owned={owned}"
                );
            }
        }

        let old_ask = "╭─ Ask ─────────╮\n│ ❯ Yes │\n│   No │\n│ Enter select · n note · Esc cancel │\n╰───────────────╯";
        let clipped_ask =
            "│   Yes │\n│ ❯ No │\n│ Enter select · n note · Esc cancel │\n╰───────────────╯";
        for (prefix, title, expected) in [
            ("", "", None),
            (old_ask, "", None),
            (clipped_ask, "", None),
            ("\n  Esc Waiting\n", "", None),
            ("", "π ⠋ Task", Some(Status::Running)),
            (
                "Ask hidden: Continue? · Enter show · Esc cancel",
                "",
                Some(Status::Waiting),
            ),
            ("Retrying 1/3 now:", "", Some(Status::Running)),
            ("\n  Esc Busy\n", "", Some(Status::Running)),
        ] {
            let pane = format!("{prefix}\n{empty}");
            let detection =
                crate::tmux::detect::detect("omp", &pane, &Observation::new(title, None, true))
                    .unwrap();
            assert_eq!(detection.status, expected, "{prefix}: {title}");
        }
        for prior in [old_ask, clipped_ask] {
            let covered = format!("{prior}\n{empty}");
            assert_eq!(
                crate::tmux::detect::detect("omp", &covered, &Observation::new("", None, false))
                    .unwrap()
                    .status,
                Some(Status::Idle),
                "{prior}"
            );
        }

        for pane in [
            OMP_HISTORY_SEARCH.replace("History", "Saved prompts"),
            format!("{OMP_HISTORY_SEARCH}\n{}", "PLUGIN\n".repeat(12)),
        ] {
            assert_eq!(
                crate::tmux::detect::detect("omp", &pane, &Observation::new("", None, true),)
                    .unwrap()
                    .status,
                None,
                "{pane}"
            );
        }
        for (pane, expected) in [
            (OMP_HISTORY_SEARCH.replace("navigate", "submit"), Status::Waiting),
            (OMP_HISTORY_SEARCH.replace(
                "│ >                                  │\n│                                    │\n",
                "",
            ), Status::Waiting),
            (format!("{OMP_HISTORY_SEARCH}\n{MINIMAL_COMPOSER_BOX}"), Status::Idle),
        ] {
            assert_eq!(
                crate::tmux::detect::detect("omp", &pane, &Observation::new("", None, true))
                    .unwrap().status,
                Some(expected),
                "{pane}"
            );
        }
    }

    #[test]
    fn test_detect_omp_status_error_retry_table() {
        let prompt_box = MINIMAL_COMPOSER_BOX;
        let br = "─".repeat(24);
        let dismissed = " Dismissed when you send your next message.";
        let banner = |msg: &str| format!("{br}\n ✖ {msg}\n{dismissed}\n{br}\n{prompt_box}");
        let over_box = |lines: &str| format!("{lines}\n{prompt_box}");
        let approval_panel = "\
╭─ Allow tool: bash ───────────────────────────────────────╮
│                                                          │
│ Command: echo approval-probe                             │
│                                                          │
│  ❯ Approve                                               │
│    Deny                                                  │
│                                                          │
│ up/down navigate  enter select  esc cancel               │
│                                                          │
╰──────────────────────────────────────────────────────────╯";

        let mut cases: Vec<(String, String, Status)> = Vec::new();

        // Any provider failure the banner can carry reads as Error.
        for msg in [
            "429 Too Many Requests (rate limited). Retry after 30s.",
            "Provider returned error: overloaded",
            "Rate limit exceeded",
            "503 Service Unavailable",
            "500 Internal Server Error",
            "websocket closed before response completion",
            "Connection refused",
            "fetch failed: socket hang up",
            "timed out after 30s",
            "terminated by upstream",
            "retry delay exceeded",
            "Output blocked by content filtering policy",
            "Unknown error",
        ] {
            cases.push((format!("banner {msg}"), banner(msg), Status::Error));
        }

        // The retry label is Running whatever spelling the delay takes.
        for delay in [
            "in 5.0s",
            "in 1m5s",
            "in 500ms",
            "in 876.5ms",
            "in 2m",
            "in 2h",
            "in 1h30m",
            "in 1d",
            "in 1d5h",
        ] {
            cases.push((
                format!("label {delay}"),
                over_box(&format!(
                    "retrying 2/3 {delay}: 429 Too Many Requests (rate limited)."
                )),
                Status::Running,
            ));
        }

        // Prose that only mentions a retry, a failure or the esc key stays Idle.
        for (name, line) in [
            (
                "curl timed out",
                "curl: (28) Operation timed out after 30000 milliseconds",
            ),
            (
                "ssh refused",
                "ssh: connect to host 10.0.0.1 port 22: Connection refused",
            ),
            (
                "terminated by user",
                "The agent was terminated by the user.",
            ),
            ("retry-after header", "Retry-After: 30"),
            ("attempt prose", "I will attempt 2/3 of the cases"),
            (
                "retrying prose",
                "The tool kept retrying 2/3 of the files before giving up.",
            ),
            (
                "retrying next batch",
                "I will be retrying 2/3 in the next batch",
            ),
            (
                "stop retrying intervals",
                "Stop retrying (2/3) in 5s intervals!",
            ),
            (
                "retry failed no prefix",
                "The tool reported retry failed after 3 attempts",
            ),
            (
                "retrying my tests",
                "I keep retrying 2/3 in my tests: still failing",
            ),
            (
                "sub agent gave up",
                "auto-retry gave up after 3 attempts: 429 Too Many Requests (rate limited).",
            ),
            ("ascii esc prose", "The keymap binds cancel to [esc]"),
            ("unicode esc prose", "The interrupt key is ⟦esc⟧"),
            (
                "maintenance esc prose",
                "Docs say: press esc (esc to cancel) during compaction",
            ),
            ("markdown working bullet", "- Working tree status is clean."),
            ("unicode markdown bullet", "• The interrupt key is [esc]"),
            ("idle recap prefix", "※ Working… ⟦esc⟧"),
            ("indented idle recap prefix", " ※ Working… ⟦esc⟧"),
            (
                "symbolic prose without hint",
                "◐ Working through the explanation",
            ),
            (
                "unindented symbolic prose pair",
                "✓ Done with step 3\nSee docs: press [esc]",
            ),
            (
                "symbolic prose pair across blank row",
                "→ Some heading\n\n The cancel key is [esc]",
            ),
            (
                "indented prose after completed sentence",
                "✓ Done with step 3.\n See docs: press [esc]",
            ),
            ("unicode quote border", "▏ quoted: press [esc]"),
            (
                "nerd markdown bullet",
                "\u{f111} The interrupt key is [esc]",
            ),
            (
                "stale terminal lines out of window",
                " Error: Retry failed after 10 attempts: …\n OK\n Done.\n Next\n Final",
            ),
        ] {
            cases.push((name.to_string(), over_box(line), Status::Idle));
        }

        // Shapes that each pin one window bound or one precedence rule.
        let pinned: [(&str, String, Status); 28] = [
            (
                "banner alt glyph",
                format!(
                    "{br}\n ✘ 429 Too Many Requests (rate limited). Retry after 30s.\n{dismissed}\n{br}\n{prompt_box}"
                ),
                Status::Error,
            ),
            (
                "terminal lines",
                over_box(
                    " Error: Retry budget exhausted after 10 retries: Unable to connect. Is the computer able to access the url?\n Error: Retry failed after 10 attempts: Unable to connect. Is the computer able to access the url?",
                ),
                Status::Error,
            ),
            (
                "banner retry failed",
                over_box(
                    "✖ Retry failed after 3 attempts: 429 Too Many Requests (rate limited).\n Dismissed when you send your next message.",
                ),
                Status::Error,
            ),
            (
                "banner no box",
                format!(
                    "{br}\n ✖ 429 Too Many Requests (rate limited). Retry after 30s.\n{dismissed}\n{br}"
                ),
                Status::Error,
            ),
            (
                "anchor pos 6 bound",
                over_box(&format!("{dismissed}\n l1\n l2\n l3")),
                Status::Error,
            ),
            (
                "anchor pos 7 out",
                over_box(&format!("{dismissed}\n l1\n l2\n l3\n l4")),
                Status::Idle,
            ),
            (
                "countdown",
                over_box("⠋ Retrying (2/3) in 30s… (esc to cancel)"),
                Status::Running,
            ),
            (
                "countdown no frame",
                over_box("Retrying (2/3) in 30s…"),
                Status::Running,
            ),
            (
                "countdown with banner",
                format!(
                    "{br}\n ✖ 429 Too Many Requests (rate limited). Retry after 30s.\n{dismissed}\n{br}\n⠋ Retrying (2/3) in 30s… (esc to cancel)\n{prompt_box}"
                ),
                Status::Running,
            ),
            (
                "countdown wrapped",
                over_box("⠋ Retrying (2/3)\nin 30s… (esc to cancel)"),
                Status::Running,
            ),
            (
                "countdown pos 6 bound",
                over_box("⠋ Retrying (2/3) in 30s… (esc to cancel)\n l1\n l2\n l3"),
                Status::Running,
            ),
            (
                "label now",
                over_box(
                    "└─ retrying 2/3 now: 429 Too Many Requests (rate limited). Retry after 30s.",
                ),
                Status::Running,
            ),
            (
                "rule repair attempt",
                over_box("Attempt 2/3 · generating…"),
                Status::Running,
            ),
            (
                "countdown cut 30|s",
                over_box("⠋ Retrying (2/3) in 30\ns… (esc to cancel)"),
                Status::Running,
            ),
            (
                "countdown cut s|ellipsis",
                over_box("⠋ Retrying (2/3) in 30s\n… (esc to cancel)"),
                Status::Running,
            ),
            (
                "tie terminal over label",
                over_box("retrying 1/3 now: Error: Retry failed after 2 attempts."),
                Status::Error,
            ),
            (
                "label prose accepted",
                over_box("I'm retrying 2/3 now: the API timed out."),
                Status::Running,
            ),
            (
                "label pos 12 bound",
                over_box(
                    "retrying 2/3 now: 429 Too Many Requests (rate limited).\n f1\n f2\n f3\n f4\n f5\n f6\n f7\n f8\n f9",
                ),
                Status::Running,
            ),
            (
                "label pos 13 out",
                over_box(
                    "retrying 2/3 now: 429 Too Many Requests (rate limited).\n f1\n f2\n f3\n f4\n f5\n f6\n f7\n f8\n f9\n f10",
                ),
                Status::Idle,
            ),
            (
                "answered approval above fresh banner",
                over_box(&format!(
                    "{approval_panel}\n ✖ 429 Too Many Requests (rate limited).\n{dismissed}"
                )),
                Status::Error,
            ),
            (
                "answered approval past filler above fresh banner",
                over_box(&format!(
                    "{approval_panel}\n l1\n l2\n ✖ 429 Too Many Requests (rate limited).\n{dismissed}"
                )),
                Status::Error,
            ),
            (
                "live approval below terminal line",
                format!(" Error: Retry budget exhausted after 10 retries: …\n{approval_panel}"),
                Status::Waiting,
            ),
            (
                "terminal line below approval without composer",
                format!("{approval_panel}\nError: Retry budget exhausted after 10 retries"),
                Status::Error,
            ),
            (
                "retry label below approval without composer",
                format!("{approval_panel}\nretrying 2/3 now: 429 Too Many Requests"),
                Status::Running,
            ),
            (
                "answered approval above banner border",
                format!(
                    "{approval_panel}\n ✖ 429 Too Many Requests (rate limited).\n{dismissed}\n{br}\n{prompt_box}"
                ),
                Status::Error,
            ),
            (
                "live countdown below answered approval",
                over_box(&format!(
                    "{approval_panel}\n⠋ Retrying (2/3) in 30s… (esc to cancel)"
                )),
                Status::Running,
            ),
            (
                "live approval below stale countdown",
                format!("⠋ Retrying (2/3) in 30s… (esc to cancel)\n{approval_panel}"),
                Status::Waiting,
            ),
            (
                "live loader below answered approval",
                format!(
                    "{approval_panel}\n⠋ Working… ⟦esc⟧\n╭── π  > GPT-5.6 Sol ─╮\n╰─ deny that         ─╯"
                ),
                Status::Running,
            ),
        ];
        cases.extend(
            pinned
                .into_iter()
                .map(|(name, pane, want)| (name.to_string(), pane, want)),
        );
        cases.push((
            "anchor over label".to_string(),
            over_box(&format!(
                "retrying 2/3 now: 429…\n ✖ 429 Too Many Requests (rate limited).\n{dismissed}"
            )),
            Status::Error,
        ));
        cases.push((
            "live approval below label".to_string(),
            format!("retrying 2/3 now: 429…\n{approval_panel}"),
            Status::Waiting,
        ));

        let terminal = "Error: Retry budget exhausted after 10 retries";
        let hint = "Processing… ⟦esc⟧";
        let prompt_footer = "│ Enter submit · ↑/↓ scroll · Esc              │\n╰──────────────────────────────────────────────╯";
        let loader = "⠹ Reading audit fixtures ⟨esc⟩";
        for (name, pane, expected) in [
            (
                "newer prompt after loader",
                format!("{loader}\n{prompt_footer}"),
                Status::Waiting,
            ),
            (
                "newer loader after prompt",
                format!("{prompt_footer}\n{loader}"),
                Status::Running,
            ),
            (
                "newer prompt after error",
                format!("{terminal}\n{prompt_footer}"),
                Status::Waiting,
            ),
            (
                "newer error after prompt",
                format!("{prompt_footer}\n{terminal}"),
                Status::Error,
            ),
        ] {
            cases.push((name.to_string(), pane, expected));
        }
        for (name, pane, expected) in [
            (
                "newer interrupt after error",
                format!("{terminal}\n{hint}"),
                Status::Running,
            ),
            (
                "newer error after interrupt",
                format!("{hint}\n{terminal}"),
                Status::Error,
            ),
            (
                "newer interrupt after dismissal",
                format!("{dismissed}\n{hint}"),
                Status::Running,
            ),
            (
                "newer dismissal after interrupt",
                format!("{hint}\n{dismissed}"),
                Status::Error,
            ),
        ] {
            cases.push((name.to_string(), pane, expected));
        }

        cases.push((
            "newer braille loader after error".to_string(),
            format!("{terminal}\n⠹ Reading audit fixtures ⟨esc⟩\n╭── π ─╮\n╰─ ─╯"),
            Status::Running,
        ));
        for (layout, live) in [
            ("braille", "⠹ Reading audit fixtures ⟨esc⟩"),
            ("symbolic", "◐ Locating audit config files ⟦esc⟧"),
            ("ascii", "/ Running requested echo probe [esc]"),
            ("wrapped", "⠹ Locating audit config files\n ⟦esc⟧"),
            ("standalone", "⎋ Working…"),
        ] {
            for (terminal_name, terminal_line) in [("error", terminal), ("dismissal", dismissed)] {
                cases.push((
                    format!("newer {layout} after {terminal_name}"),
                    format!("{terminal_line}\n{live}"),
                    Status::Running,
                ));
                cases.push((
                    format!("newer {terminal_name} after {layout}"),
                    format!("{live}\n{terminal_line}"),
                    Status::Error,
                ));
            }
        }

        for (name, pane, expected) in &cases {
            assert_eq!(detect_omp_status(pane), *expected, "case: {name}");
        }
    }

    const OMP_LIVE_APPROVAL_PANEL: &str = "\
⠸ Working… ⟦esc⟧
╭─ Allow tool: bash ───────────────────────────────────────╮
│                                                          │
│ Command: echo appr-probe-19                              │
│                                                          │
│  ❯ Approve                                               │
│    Deny                                                  │
│                                                          │
│ up/down navigate  enter select  esc cancel               │
│                                                          │
╰──────────────────────────────────────────────────────────╯";

    #[test]
    fn test_detect_omp_status_waiting_on_real_approval_panel() {
        let cases = [
            OMP_LIVE_APPROVAL_PANEL,
            "\
╭─ Tool approval required ─────────────────────────────────╮
│ Tool: custom_tool                                        │
│                                                          │
│  ❯ Allow this request                                    │
│    Always allow                                          │
│    Cancel                                                │
│                                                          │
│ ↑/↓ navigate · Enter select · Esc cancel                │
╰──────────────────────────────────────────────────────────╯",
            "\
╭─ Allow tool: bash ───────────────────────────────────────╮
│                                                          │
│ Command: for f in $(find . -type f | head -400); do      │
│   echo $f; grep -R audit --include=*.rs $f; done         │
│   echo done-with-scan                                    │
│                                                          │
│  ❯ Approve                                               │
│    Deny                                                  │
│                                                          │
│ up/down navigate  enter select  esc cancel               │
│                                                          │
╰──────────────────────────────────────────────────────────╯",
            "\
╭─ Allow tool: custom_tool ────────────────────────────────╮
│                                                          │
│  ❯ Approve                                               │
│    Deny                                                  │
│                                                          │
│ up/down navigate  enter select  esc cancel               │
│                                                          │
╰──────────────────────────────────────────────────────────╯",
        ];
        for (i, pane) in cases.iter().enumerate() {
            assert_eq!(detect_omp_status(pane), Status::Waiting, "case {i}");
        }
    }

    #[test]
    fn test_detect_omp_status_waiting_on_standard_confirmation() {
        let unicode = "\
╭─ Confirm operation ─────────────────────────────────────╮
│                                                         │
│  ❯ Yes                                                  │
│    No                                                   │
│                                                         │
│ ↑/↓ navigate  ⏎ select  ⎋ cancel                        │
│                                                         │
╰─────────────────────────────────────────────────────────╯";
        let ascii = "\
+-- Continue? ---------------------------------------------+
| > Yes                                                   |
|   No                                                    |
| up/down navigate  enter select  esc cancel             |
+---------------------------------------------------------+";
        let composer = "╭── π > GPT-6-Sol ─╮\n╰─ ─╯";
        let cases = [
            ("live unicode", unicode.to_string(), Status::Waiting),
            (
                "live selector above blocked status band",
                format!("{unicode}\n  ⎋ Waiting\n╭── ⠋ 16s > model status ─╮\n╰─"),
                Status::Waiting,
            ),
            (
                "new turn after selector",
                format!("{unicode}\n  ⎋ Working…\n╭── ⠋ 16s > model status ─╮\n╰─"),
                Status::Running,
            ),
            ("live ascii", ascii.to_string(), Status::Waiting),
            (
                "answered selector",
                format!("{unicode}\n{composer}"),
                Status::Idle,
            ),
            (
                "running after selection",
                format!("{unicode}\n⠸ Working… ⟦esc⟧\n{composer}"),
                Status::Running,
            ),
            (
                "unrelated yes/no prose",
                format!("Yes or No?\n{composer}"),
                Status::Idle,
            ),
        ];
        for (name, pane, expected) in cases {
            assert_eq!(detect_omp_status(&pane), expected, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_running_loaders() {
        let box_unicode = "╭── π ─╮\n╰─ ─╯";
        let box_ascii = "+-- pi ---+\n+- -------+";
        let answered_panel = "\
╭─ Allow tool: bash ───────────────────────────────────────╮
│                                                          │
│ Command: echo approval-probe                             │
│                                                          │
│  ❯ Approve                                               │
│    Deny                                                  │
│                                                          │
│ up/down navigate  enter select  esc cancel               │
│                                                          │
╰──────────────────────────────────────────────────────────╯";
        let cases = [
("unicode default", format!("⠋ Working… ⟦esc⟧\n{box_unicode}")),
("interrupt hint without spinner", format!("Processing… ⟦esc⟧\n{box_unicode}")),
            (
                "unicode intent",
                format!("⠴ Set permissions on audit bait path ⟦esc⟧\n{box_unicode}"),
            ),
            (
                "nerd intent",
                format!("⠹ Reading audit fixtures ⟨esc⟩\n{box_unicode}"),
            ),
            (
                "custom symbolic frame",
                format!("◐ Working… ⟦esc⟧\n{box_unicode}"),
            ),
            (
                "ascii intent",
                format!("/ Running requested echo probe [esc]\n{box_ascii}"),
            ),
            (
                "manual compaction",
                format!("⠼ Compacting context... (esc to cancel)\n{box_unicode}"),
            ),
            (
                "wrapped ascii ellipsis maintenance",
                format!("⠼ Compacting context...\n (esc to cancel)\n{box_unicode}"),
            ),
            (
                "auto compaction",
                format!("⠼ Auto-compacting context... (esc to cancel)\n{box_unicode}"),
            ),
            (
                "context maintenance",
                format!("⠋ Context overflow detected, Auto context-full maintenance… (esc to cancel)\n{box_unicode}"),
            ),
            (
                "auto handoff",
                format!("⠋ Response incomplete, Auto-handoff… (esc to cancel)\n{box_unicode}"),
            ),
            (
                "wrapped unicode intent",
                format!("⠹ Locating audit config files in parent tree\n ⟦esc⟧\n{box_unicode}"),
            ),
            (
                "wrapped custom symbolic frame",
                format!("◐ Locating audit config files in parent tree\n ⟦esc⟧\n{box_unicode}"),
            ),
            (
                "wrapped ascii intent",
                format!("/ Locating audit config files in parent tree\n [esc]\n{box_ascii}"),
            ),
            (
                "fresh loader below answered approval",
                format!("{answered_panel}\n⠋ Working… ⟦esc⟧\n{box_unicode}"),
            ),
        ];
        for (name, pane) in &cases {
            assert_eq!(detect_omp_status(pane), Status::Running, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_multiline_task_composer() {
        let band = "╭── ⠏ 1h > ◒ GPT-5.6-Sol > branch ⚙ 1 < Corriger tous les fin… ──╮";
        for (name, interrupt, header, body) in [
            (
                "localized task",
                "  ⎋ Poursuivre suite contrainte",
                band.to_string(),
                "│ draft first line │\n".to_string(),
            ),
            (
                "without task segment",
                "  ⎋ Poursuivre suite contrainte",
                band.replace(" ⚙ 1 < Corriger tous les fin…", ""),
                "│ draft first line │\n".to_string(),
            ),
            (
                "canonical interrupt",
                "  ⎋ Working…",
                band.to_string(),
                "│ draft first line │\n".to_string(),
            ),
            (
                "wrapped interrupt",
                "  ⎋ Searching the parent tree\n continuation",
                band.to_string(),
                "│ draft first line │\n".to_string(),
            ),
            (
                "composer at capture boundary",
                "  ⎋ Poursuivre suite contrainte",
                band.to_string(),
                "│ draft │\n".repeat(27),
            ),
            (
                "draft resembles activity",
                "  ⎋ Poursuivre suite contrainte",
                band.to_string(),
                "│ Working… │\n│ 1s > fake timer │\n│ ╭── fake header │\n".to_string(),
            ),
        ] {
            let pane = format!("{interrupt}\n{header}\n{body}╰─ draft last line ─╯");
            assert_eq!(detect_omp_status(&pane), Status::Running, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_multiline_composer_rejects_stale_activity() {
        let active = "  ⎋ Poursuivre suite contrainte\n╭── ⠏ 1h > model status ──╮\n│ draft │\n╰─ continued draft ─╯";
        let approval = "│ ❯ Approve │\n│ Deny │\n│ up/down navigate  enter select  esc cancel │";
        let idle = "╭── π > model status ──╮\n│ draft │\n╰─ continued draft ─╯";
        for (name, pane, expected) in [
            (
                "no interrupt",
                active.replace("  ⎋ Poursuivre suite contrainte\n", ""),
                Status::Idle,
            ),
            ("elapsed clock", active.replace("⠏", "⏱"), Status::Idle),
            (
                "duration prose",
                active.replace("⠏ 1h > model status", "x 1h saved per run"),
                Status::Idle,
            ),
            (
                "new idle composer",
                format!("{active}\n{idle}"),
                Status::Idle,
            ),
            (
                "fake timer inside idle draft",
                idle.replace("│ draft │", "│ 1s > fake timer │"),
                Status::Idle,
            ),
            (
                "frame without its bottom border",
                active.replace("╰─ continued draft ─╯", "│ continued draft │"),
                Status::Running,
            ),
            (
                "output painted over the composer body",
                active.replace("│ draft │", "Completed response."),
                Status::Running,
            ),
            (
                "lower terminal error",
                format!("{active}\nError: Retry budget exhausted after 10 retries"),
                Status::Error,
            ),
            (
                "lower approval",
                format!("{active}\n{approval}"),
                Status::Waiting,
            ),
            (
                "lower active composer",
                format!("{approval}\n{active}"),
                Status::Running,
            ),
        ] {
            assert_eq!(detect_omp_status(&pane), expected, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_band_hint_above_the_narrow_windows() {
        let filler = " context 40%\n tokens 1000\n cost 0.42\n branch main";
        for (name, pane) in [
            (
                "Unicode band, hint above the compact window",
                format!("  \u{238B} Working\u{2026}\n{filler}\n\u{256D}\u{2500}\u{2500} \u{2839} 4m > model status \u{2500}\u{2500}\u{256E}\n\u{2570}\u{2500} draft \u{2500}\u{256F}"),
            ),
            (
                "ascii band, hint above the compact window",
                format!("  \u{238B} Working\u{2026}\n{filler}\n+== \u{2839} 4m == model status\n+-- draft --"),
            ),
            (
                "Unicode composer, hint above the composer window",
                "  \u{238B} Working\u{2026}\n context 40%\n tokens 1000\n\u{256D}\u{2500}\u{2500} \u{2839} 4m > model status \u{2500}\u{2500}\u{256E}\n\u{2502} draft \u{2502}\n\u{2570}\u{2500} continued draft \u{2500}\u{256F}".to_string(),
            ),
        ] {
            assert_eq!(detect_omp_status(&pane), Status::Running, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_running_on_active_brand() {
        let cases = [
            (
                "captured default band",
                "  ⎋ Working…\n ⠸ 1s  > ⬢ RCA Slow Turn > 🌳 …-rca ▶─13%─┃128K─\n╰─",
            ),
            (
                "captured bordered default band",
                "  ⎋ Waiting\n╭── ⠋ 16s  > ⬢ GPT-5.6-Terra · ◒ high > 📁 …4260 ▶─4%─┃272K───╮\n╰─                                                                      ─╯",
            ),
            (
                "bordered ascii band",
                "  esc Working...\n+-- - 1s > [M] RCA Slow Turn >-13%--:|128K--+\n+-------------------------------------------+",
            ),
            (
                "narrow unicode band",
                "  ⎋ Working…\n ⠧ 37s > ⬢ RCA Slow Turn ▶─13%─┃128K─\n╰─",
            ),
            (
                "nerd symbols",
                "  󱊷 Working…\n ⠹ 59s  host  model\n╰─",
            ),
            (
                "ascii symbols",
                "  esc Working...\n - 1m > model default\n+-",
            ),
            (
                "configured single-cell symbols",
                "  CANCEL Working…\n X 2h / model status\n╰─",
            ),
            (
                "configured interrupt and separator",
                "  CANCEL Frobnicate quux\n ⠋ 2s ▶ RCA Slow Turn ▶ branch\n╰─",
            ),
            (
                "separator none",
                "  ⎋ Working…\n ⠋ 3s ⬢ Model status\n╰─",
            ),
            (
                "pipe separator",
                "  esc Working...\n / 4s | Model status\n+-",
            ),
            (
                "wrapped working message",
                "  ⎋ Locating files in the parent tree\n continuation\n ⠋ 0s > model status\n╰─",
            ),
            (
                "timer-only narrow band",
                "  ⎋ Waiting\n╭── ⠋ 16s ─╮\n╰─",
            ),
            (
                "status preset without pi segment",
                "  ⎋ Working…",
            ),
            (
                "timer-only nerd band",
                "  󱊷 Working…\n ⠋ 0s ",
            ),
        ];
        for (name, pane) in cases {
            assert_eq!(detect_omp_status(pane), Status::Running, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_running_on_active_statusline() {
        for pane in [
            // claude shape with task band and separate statusline
            "  ⎋ Capturing live sessions\n\
                 ───── ⚙ 1 · Review PR · ⏱ 28.6s ─\n\
                 ❯\n\
                 ───────────────────────────────────\n\
                  ⠏ 28s · 🖥 host · 🏃 Prewalk",
            // compaction on claude shape
            " ⠧ Auto server compaction… (esc to cancel)\n\
                 ─ 👥 5 agents · Fix unresolved · ⏱ 9h12m ─\n\
                 ❯\n\
                 ───────────────────────────────────\n\
                  ⠼ 16m · 🖥 host",
            // compaction on compact Unicode band
            " ⠧ Auto server compaction… (esc to cancel)\n\
                 ╭── ⠼ 16m > model status ──╮\n\
                 ╰─ draft ─╯",
            // compaction on multiline Unicode composer
            " ⠧ Auto server compaction… (esc to cancel)\n\
                 ╭── ⠼ 16m > model status ──╮\n\
                 │ draft │\n\
                 ╰─ continued draft ─╯",
            // rule shape
            "  ⎋ Running tests\n\
                 ── ⚙ 1 · Test · ⏱ 4s ──\n\
                 ❯\n\
                  ⠦ 5s · 🖥 host",
            // pi shape
            "  ⎋ Running tools\n\
                 ───────────────────────────────────\n\
                 Ask anything, edit files, run tools\n\
                 ───────────────────────────────────\n\
                  ⠧ 12s · 🖥 host · gallery",
            // borderless shape
            "  ⎋ Working…\n\
                 ❯ Ask anything\n\
                  ⠙ 1m · 🖥 host",
            // field shape
            "  ⎋ Working…\n\
                 ▐ Ask anything ▌\n\
                  ⠸ 3s · 🖥 host",
            // rail shape
            "  ⎋ Working…\n\
                 ▎ Ask anything\n\
                  ⠴ 45s · 🖥 host",
            // band shape
            "  ⎋ Working…\n\
                  ⠦ 6s > ⬢ Sonnet > 🗺 Plan\n\
                 ╰─ Ask anything ─╯",
            // active statusline with quoted selector hint is still running
            "  ⎋ Running tests\n\
                 │ up/down navigate  enter select  esc cancel │\n\
                 ❯\n\
                 ───────────────────────────────────\n\
                  ⠏ 28s · 🖥 host",
        ] {
            assert_eq!(detect_omp_status(pane), Status::Running, "{pane}");
        }
    }

    #[test]
    fn test_detect_omp_status_active_brand_uses_lowest_marker() {
        let band = "⎋ Working…\n⠸ 1s > model status";
        let approval = "│ ❯ Approve │\n│ Deny │\n│ up/down navigate  enter select  esc cancel │";
        let statusline = "⎋ Working…\n⠏ 1s · 🖥 host";
        let error = "Error: Retry budget exhausted after 10 retries";
        let dismissed = "Dismissed when you send your next message.";
        let cases = [
            (
                "lower approval wins",
                format!("{band}\n{approval}"),
                Status::Waiting,
            ),
            (
                "lower terminal error wins",
                format!("{band}\n{error}"),
                Status::Error,
            ),
            (
                "newer active band wins over older terminal error",
                format!("{error}\n{band}\n╰─"),
                Status::Running,
            ),
            (
                "newer statusline wins over older terminal error",
                format!("{error}\n{statusline}\n❯\n╰─"),
                Status::Running,
            ),
            (
                "newer terminal error wins over older statusline",
                format!("{statusline}\n╰─\n{error}"),
                Status::Error,
            ),
            (
                "newer active band wins over older dismissal",
                format!("{dismissed}\n{band}\n╰─"),
                Status::Running,
            ),
            (
                "newer dismissal wins over older active band",
                format!("{band}\n{dismissed}"),
                Status::Error,
            ),
            (
                "lower active band wins",
                format!("{approval}\n{band}\n╰─"),
                Status::Running,
            ),
            (
                "newer non-Working activity below an older selector",
                format!("{approval}\n⎋ Running tests\n❯\n───────────────────────────────────\n ⠏ 28s · 🖥 host"),
                Status::Running,
            ),
            (
                "lower approval wins over active statusline",
                format!("⎋ Running tests\n{approval}\n❯\n───────────────────────────────────\n ⠏ 28s · 🖥 host"),
                Status::Waiting,
            ),
        ];
        for (name, pane, expected) in cases {
            assert_eq!(detect_omp_status(&pane), expected, "case: {name}");
        }
    }

    #[test]
    fn test_detect_omp_status_waiting_on_plan_review_overlay() {
        let cases = [
            (
                "actions focus (ascii)",
                "\
| Plan mode - next step                                                        |
| > Approve and execute                                                        |
|   Approve and compact context                                                |
|   Approve and keep context (~28k / 1m)                                       |
|   Refine plan                                                                |
|   Save and quit                                                              |
+------------------------------------------------------------------------------+
| ↑↓ select · ⏎ confirm · c copy · tab regions · Ctrl+G editor · esc cancel    |
+------------------------------------------------------------------------------+",
            ),
            (
                "toc focus (unicode)",
                "\
│ Plan mode - next step                                                        │
│   Approve and execute                                                        │
│   Approve and compact context                                                │
│   Approve and keep context (~28k / 1m)                                       │
│ ❯ Refine plan                                                                │
│   Save and quit                                                              │
├──────────────────────────────────────────────────────────────────────────────┤
│ ↑↓ section · ⏎ open · a annotate · d delete · u undo · tab regions · esc cancel │
╰──────────────────────────────────────────────────────────────────────────────╯",
            ),
            (
                "body focus (nerd)",
                "\
│ Plan mode - next step                                                        │
│   Approve and execute                                                        │
│   Approve and compact context                                                │
│   Approve and keep context (~28k / 1m)                                       │
│   Refine plan                                                                │
│ \u{f054} Save and quit                                                      │
├──────────────────────────────────────────────────────────────────────────────┤
│ ↑↓ scroll · ⇧ faster · pgup/pgdn · g/G ends · tab regions · esc cancel      │
╰──────────────────────────────────────────────────────────────────────────────╯",
            ),
        ];
        for (name, pane) in cases {
            assert_eq!(detect_omp_status(pane), Status::Waiting, "case: {name}");
        }
    }

    #[test]
    fn omp_activity_survives_rendering_tunables_and_plugin_footers() {
        let cases = [
            ("band", " ⠋ 1s > model\n╰─"),
            ("box", "\n╭── ⠋ 1s > model ──╮\n╰────────────────────╯"),
            (
                "ascii box",
                "\n+-- / 1s > model --+\n+- Shift+Tab to change thinking effort -+",
            ),
            (
                "claude",
                "\n────────────────────\n❯\n────────────────────\n ⠋ 1s > model",
            ),
            (
                "pi",
                "\n────────────────────\nAsk anything\n────────────────────\n ⠋ 1s > model",
            ),
            ("rule", "\n────────────────────\n❯\n ⠋ 1s > model"),
            ("borderless", "\n❯ Ask anything\n ⠋ 1s > model"),
            ("field", "\n▐ Ask anything ▌\n ⠋ 1s > model"),
            ("rail", "\n▎ Ask anything\n ⠋ 1s > model"),
            ("empty segments", "\n╰─"),
            ("right-hand pi", " host > model > ⠋ 1s\n╰─"),
        ];
        for (name, composer) in cases {
            let pane = format!(
                "Previous output\n\n  ⎋ Une activité quelconque\n{composer}\nPLUGIN_A\nPLUGIN_B\nPLUGIN_C"
            );
            assert_eq!(detect_omp_status(&pane), Status::Running, "{name}: {pane}");
        }
    }

    fn observed_omp(pane: &str, title: &str, owned: bool) -> Status {
        super::super::detect::detect("omp", pane, &Observation::new(title, None, owned))
            .and_then(|d| d.status)
            .unwrap()
    }

    #[test]
    fn omp_interrupt_keys_require_a_loader_margin_or_timer() {
        for key in [
            "Ctrl+󰘶 Q",
            "󰘴 󰘵 Q",
            "Option+Cmd+PgDn",
            "Ctrl++",
            "+",
            "PgUp",
            "Ins",
            "⌫",
            "q",
            "I",
        ] {
            for (margin, slot, message, expected) in [
                ("  ", "", "Any activity label", Status::Running),
                (
                    " ",
                    "\n ⠋ 1s > model",
                    "Any activity label",
                    Status::Running,
                ),
                (" ", "", "Any activity label", Status::Idle),
                ("   ", "", "Any activity label", Status::Idle),
                ("  \t", "", "Any activity label", Status::Idle),
                ("  ", "", "to retry", Status::Idle),
            ] {
                let pane = format!(
                    "Output\n\n{margin}{key} {message}\n{slot}\n╰─\n{}",
                    "PLUGIN\n".repeat(12)
                );
                assert_eq!(observed_omp(&pane, "", true), expected, "{pane}");
            }
        }
        assert_eq!(
            observed_omp("Output\n\n  q Any activity label\n\n╰─\nCAVEMAN", "", false),
            Status::Idle
        );
    }

    #[test]
    fn omp_error_diagnostics_keep_source_rows_and_respect_banner_boundaries() {
        for (body, expected) in [
            ("--------------------\n ✘ Provider denied request", Some("Provider denied request")),
            ("continued provider failure", Some("continued provider failure")),
            (
                "--------------------\n [!!] Provider denied request\n  first detail\n\n  second detail\n  final detail",
                Some("Provider denied request\n  first detail\n\n  second detail\n  final detail"),
            ),
            ("--------------------", None),
            ("--------------------\n ✘", None),
            (
                "╭── pi > model ──╮\n│ unrelated draft │\n╰────────────────╯\n provider fragment",
                None,
            ),
            ("unrelated transcript\n\nprovider fragment", None),
            (
                "old failure\n Dismissed when you send your next message.\n--------------------",
                None,
            ),
        ] {
            let pane = format!(
                "{body}\n Dismissed when you\n send your next\n message.\n--------------------\n\n\
                 pi > model\n╰─\n{}",
                "PLUGIN\n".repeat(12)
            );
            let detection =
                super::super::detect::detect("omp", &pane, &Observation::new("", None, true))
                    .unwrap();
            assert_eq!(detection.status, Some(Status::Error), "{body}");
            assert_eq!(detection.diagnostic, expected, "{body}");
        }
    }

    #[test]
    fn omp_retained_banner_diagnostic_does_not_follow_another_winner() {
        let banner = "--------------------\n Provider request denied\n\
                      Dismissed when you send your next message.\n--------------------";
        for (current, expected) in [
            (" pi > model\n╰─", Status::Error),
            (
                " ⠋ Auto server compaction…\n pi > model\n╰─",
                Status::Running,
            ),
            (OMP_LIVE_APPROVAL_PANEL, Status::Waiting),
            (
                " pi > model\n╰─\nError: Retry budget exhausted after 10 retries",
                Status::Error,
            ),
        ] {
            let pane = format!("{banner}\n\n{current}\nPLUGIN");
            let detection =
                super::super::detect::detect("omp", &pane, &Observation::new("", None, true))
                    .unwrap();
            assert_eq!(detection.status, Some(expected), "{current}");
            assert_eq!(
                detection.diagnostic,
                (current == " pi > model\n╰─").then_some("Provider request denied"),
                "{current}"
            );
        }
        let pane = format!("{banner}\n\n pi > model\n╰─\n{}", "PLUGIN\n".repeat(12));
        let unowned =
            super::super::detect::detect("omp", &pane, &Observation::new("", None, false)).unwrap();
        assert_eq!(unowned.status, Some(Status::Idle));
        assert_eq!(unowned.diagnostic, None);

        let legacy = super::super::detect::detect(
            "omp",
            "Unknown editor\nDismissed when you send your next message.",
            &Observation::new("", None, false),
        )
        .unwrap();
        assert_eq!(legacy.status, Some(Status::Error));
        assert_eq!(legacy.diagnostic, None);
    }

    #[test]
    fn omp_native_maintenance_outlives_the_turn_meter_and_retained_error() {
        let error = "--------------------\n AOE failure\n Dismissed when you send your next message.\n--------------------";
        for widget in [
            " ⠋ Retrying (1/2) in 1m… (⎋ to cancel)",
            " ⠋ Compacting context... (q to cancel)",
            " 󰔟 Any maintenance label (Ctrl+󰘶 Q to cancel)",
            " ⠋ Any maintenance label ( to cancel)",
            " ⠋ Any maintenance label\n (Ctrl+⇧Q to\n cancel)",
            " ⠋ Retrying (1/2) in 1.5s…",
            " ⠋ Retrying (1/2) in 2h30m…",
            " ⠋ Auto server compaction…",
        ] {
            for slot in ["", " π > model"] {
                let pane = format!("{error}\n\n{widget}\n{slot}\n╰─\n{}", "PLUGIN\n".repeat(12));
                assert_eq!(
                    observed_omp(&pane, "", true),
                    Status::Running,
                    "{widget}: {slot}"
                );
                assert_eq!(
                    observed_omp(&pane, "", false),
                    Status::Idle,
                    "{widget}: unowned"
                );
            }
        }
    }

    #[test]
    fn omp_native_error_caption_survives_wrapping_clipping_and_footer_rows() {
        for composer in [
            " pi > model\n╰─",
            "╭── pi > model ──╮\n╰────────────────╯",
            "+-- pi > model --+\n+----------------+",
            "────────────────────\n❯\n────────────────────\n pi > model",
            "────────────────────\nAsk anything\n────────────────────\n pi > model",
            "────────────────────\n❯\n pi > model",
            "❯ Ask anything\n pi > model",
            "▐ Ask anything ▌\n pi > model",
            "▎ Ask anything\n pi > model",
        ] {
            for opener in ["--------------------\n AOE failure", "continued failure"] {
                let pane = format!(
                    "{opener}\n Dismissed when you\n send your next\n message.\n--------------------\n\n{composer}\n{}",
                    "PLUGIN\n".repeat(12)
                );
                assert_eq!(
                    observed_omp(&pane, "π > Task", true),
                    Status::Error,
                    "{composer}"
                );
                assert_eq!(
                    observed_omp(&pane, "π > Task", false),
                    Status::Idle,
                    "{composer}: unowned"
                );
            }
        }
        assert_eq!(
            observed_omp(
                "Unknown editor\nDismissed when you send your next message.",
                "",
                false
            ),
            Status::Error
        );
    }

    #[test]
    fn omp_empty_working_messages_keep_the_widget_boundary() {
        for working in ["  ⎋", "  󱊷", "  Esc", "  Ctrl+X", "  q"] {
            let pane = format!("Output\n\n{working}\n\n╰─\nPLUGIN_A\nPLUGIN_B\nPLUGIN_C");
            assert_eq!(observed_omp(&pane, "", true), Status::Running, "{working}");
        }
        for widget in ["Unknown widget", "CUSTOM WIDGET"] {
            let pane = format!("Output\n\n  Esc Earlier activity\n\n{widget}\n\n╰─\nPLUGIN");
            assert_eq!(observed_omp(&pane, "", true), Status::Idle, "{widget}");
        }
    }

    #[test]
    fn omp_passive_widget_keys_do_not_supply_working_controls() {
        for widget in [
            "I am done.",
            "- Everything is done.",
            "Enter the meeting notes",
        ] {
            for margin in ["", " "] {
                let pane =
                    format!("Output\n\n  Esc Earlier work\n\n{margin}{widget}\n\n╰─\nCAVEMAN");
                assert_eq!(observed_omp(&pane, "", true), Status::Idle, "{pane}");
            }
        }
    }

    #[test]
    fn omp_right_aligned_idle_title_hud_is_not_activity() {
        for name in ["Daily notes", "I am done.", "Enter the meeting notes"] {
            for width in [80, 120] {
                let pane = format!(
                    "\n{name:>width$}\n ⬢ Local ▶──────7%────────32K─\n╰─\n{}",
                    "PLUGIN\n".repeat(12)
                );
                for title in ["", &format!("π: {name}")] {
                    assert_eq!(
                        observed_omp(&pane, title, true),
                        Status::Idle,
                        "{pane}: {title}"
                    );
                }
                assert_eq!(
                    observed_omp(&pane, "π ⠋ Task", true),
                    Status::Running,
                    "{pane}"
                );
            }
        }
    }

    #[test]
    fn omp_box_drafts_cannot_supply_modal_controls() {
        for composer in [
            "╭────────────────────╮\n│ Normal draft       │\n│ Enter submit · Esc cancel │\n╰─ Other draft      ─╯",
            "╭────────────────────╮\n│ Normal draft       │\n│ Enter submit · Esc cancel │\n╰─                  ─╯",
            "╭────────────────────╮\n│ Enter submit · Esc cancel │\n│ IME draft\n╰────────────────────╯",
            "╭────────────────────╮\n│ Enter submit · Esc cancel │\n│ \n╰────────────────────╯",
        ] {
            for (title, expected) in [("", Status::Idle), ("π ⠋ Task", Status::Running)] {
                assert_eq!(
                    observed_omp(&format!("{composer}\nCAVEMAN"), title, true),
                    expected,
                    "{composer}: {title}"
                );
            }
        }
        let dialog = "╭────────────────────╮\n│ >                  │\n│ ⏎ submit  ⎋ cancel │\n│                    │\n╰────────────────────╯\nCAVEMAN";
        assert_eq!(observed_omp(dialog, "", true), Status::Waiting);
    }

    #[test]
    fn omp_title_supplements_missing_screen_evidence_without_inventing_attention() {
        for (title, expected) in [
            ("π ⠋ Task", Status::Running),
            ("π ● Task", Status::Running),
            ("π / Task", Status::Running),
            ("π : Task", Status::Running),
            ("π ⠋", Status::Running),
            ("π: Task", Status::Idle),
            ("π ! Task", Status::Idle),
            ("π > Task", Status::Idle),
            ("π ⠋not-a-frame", Status::Idle),
            ("Other application", Status::Idle),
        ] {
            assert_eq!(
                observed_omp("Custom editor\nPLUGIN", title, true),
                expected,
                "{title}"
            );
        }
        assert_eq!(
            observed_omp("Custom editor", "π ⠋ Task", false),
            Status::Idle
        );
        let pane = format!(
            "Output\n\n  Esc Busy\n ⠋ 1s > model\n╰─\n{}",
            "PLUGIN\n".repeat(12)
        );
        assert_eq!(observed_omp(&pane, "π ⠋ Task", false), Status::Idle);
    }

    #[test]
    fn omp_stock_dialogs_outrank_working_titles_even_when_clipped() {
        for controls in [
            "⏎ submit  ⎋ cancel",
            "󰌑 submit  󱊷 cancel",
            "Enter submit  Esc cancel",
            "Ctrl+Q/Ctrl+Enter submit  Esc cancel  Ctrl+G external editor",
            "Up/Down navigate  Enter select  Esc cancel",
            "Enter select · n note · Up/Down move · Esc cancel · Alt+H hide",
            "Esc to paste inline",
        ] {
            let pane = format!(
                "Output\n\n  Esc Busy\n╭─ Question ─────╮\n│ > Proceed     │\n│   Stop        │\n│ {controls} │\n╰───────────────╯\n{}",
                "PLUGIN\n".repeat(12)
            );
            assert_eq!(
                observed_omp(&pane, "π ⠋ Task", true),
                Status::Waiting,
                "{controls}"
            );
        }
        let clipped = format!("│ continued input │\n│ Ctrl+Q/Ctrl+Enter submit  Esc cancel │\n│                 │\n╰─────────────────╯\n{}", "PLUGIN\n".repeat(12));
        assert_eq!(observed_omp(&clipped, "π ⠋ Task", true), Status::Waiting);
    }

    #[test]
    fn omp_checkbox_questions_preserve_waiting_without_scroll_hints() {
        for (ascii, cursor, controls) in [
            (true, ">", "Space toggle · Enter next · Up/Down move · Tab/Left/Right question · Esc cancel · Alt+H hide"),
            (false, "❯", "␣ toggle · ⏎ next · ↑/↓ move · ⇥/←/→ question · ⎋ cancel · Alt+H hide"),
            (false, "\u{f054}", "\u{f1050} toggle · \u{f0311} next · ↑/↓ move · \u{f0312}/←/→ question · \u{f12b7} cancel"),
        ] {
            let (top, side, bottom) = if ascii {
                ("+- Ask ------------------+", "|", "+------------------------+")
            } else {
                ("╭─ Ask ──────────────────╮", "│", "╰────────────────────────╯")
            };
            let pane = format!(
                "{top}\n{side} first · second · Submit {side}\n{side} {cursor} [ ] Alpha {side}\n{side}   [ ] Beta {side}\n{side} {controls} {side}\n{bottom}\n{}",
                "PLUGIN\n".repeat(12)
            );
            for title in ["", "π ⠋ Task"] {
                assert_eq!(observed_omp(&pane, title, true), Status::Waiting, "{pane}: {title}");
            }
        }

        for pane in [
            "╭─ Ask ──────────────────╮\n│ [ ] Alpha │\n│ Space toggle · Enter next · Esc cancel │\n╰────────────────────────╯",
            "╭────────────────────────╮\n│ > [ ] Alpha │\n│ Space toggle · Enter next · Esc cancel │\n╰─ Draft text ────────────╯",
        ] {
            for (title, expected) in [("", Status::Idle), ("π ⠋ Task", Status::Running)] {
                assert_eq!(observed_omp(pane, title, true), expected, "{pane}: {title}");
            }
        }
    }

    #[test]
    fn omp_paged_questions_wait_without_a_visible_selection() {
        for (top, side, separator, bottom, controls) in [
            (
                "+- Ask --------+",
                "|",
                "+--------------+",
                "+--------------+",
                "Enter select · n note · Up/Down · Esc cancel · PgUp/PgDn ↕",
            ),
            (
                "+- Ask --------+",
                "|",
                "+--------------+",
                "+--------------+",
                "Space toggle · Enter next · Tab/Left/Right question · Esc cancel",
            ),
            (
                "╭─ Ask ────────╮",
                "│",
                "├──────────────┤",
                "╰──────────────╯",
                "⏎ select · n note · ↑/↓ · ⎋ cancel",
            ),
            (
                "╭─ Ask (9s) ───╮",
                "│",
                "├──────────────┤",
                "╰──────────────╯",
                "\u{f1050} toggle · \u{f0311} next · \u{f0312}/←/→ question · \u{f12b7} cancel",
            ),
            (
                "╭─ Ask ────────╮",
                "│",
                "├──────────────┤",
                "╰──────────────╯",
                "Ctrl+T toggle · Ctrl+J next · k/j question · Ctrl+C cancel",
            ),
        ] {
            for clipped in [false, true] {
                let header = if clipped {
                    String::new()
                } else {
                    format!("{top}\n")
                };
                let pane = format!("{header}{side} preview line 20 {side}\n{side} preview line 21 {side}\n{separator}\n{side} {controls} {side}\n{bottom}\n{}", "PLUGIN\n".repeat(12));
                for title in ["", "π ⠋ Task"] {
                    assert_eq!(
                        observed_omp(&pane, title, true),
                        Status::Waiting,
                        "{pane}: {title}"
                    );
                }
            }
        }
        for pane in [
            "╭─ Ask ────────╮\n│ preview │\n├──────────────┤\n│ Enter select │\n╰──────────────╯",
            "╭──────────────╮\n│ preview │\n│ ├──────────┤ │\n│ Enter select · Esc cancel │\n╰──────────────╯",
        ] {
            assert_eq!(observed_omp(pane, "", true), Status::Idle, "{pane}");
        }
    }

    #[test]
    fn omp_session_picker_accepts_bracketed_controls() {
        for controls in [
            "Delete/Backspace delete · Enter select · Tab all projects · Esc cancel",
            "⏎ select · ⇥ current folder · ⎋ cancel",
            "\u{f0311} select · \u{f0312} all projects · \u{f12b7} cancel",
            "Ctrl+[ select · Ctrl+C cancel",
        ] {
            let pane = format!("╭─ Resume Session ───╮\n│ > Saved task │\n│ just now · 1kB │\n│ [{controls}] │\n╰────────────────────╯\n{}", "PLUGIN\n".repeat(12));
            for title in ["", "π ⠋ Task"] {
                assert_eq!(
                    observed_omp(&pane, title, true),
                    Status::Waiting,
                    "{pane}: {title}"
                );
            }
        }
        for controls in [
            "[Delete/Backspace delete · Enter select · Esc cancel",
            "[[Delete/Backspace delete · Enter select · Esc cancel]]",
        ] {
            let pane = format!(
                "╭─ Resume Session ───╮\n│ > Saved task │\n│ {controls} │\n╰────────────────────╯"
            );
            assert_eq!(observed_omp(&pane, "", true), Status::Idle, "{pane}");
        }
    }

    #[test]
    fn omp_hidden_ask_stays_pending_until_independent_work_resumes() {
        for hidden in [
            "Ask hidden: Continue? · Alt+H/Enter show · Esc cancel",
            "Ask (60s) hidden: ……",
            "Ask hidden: Continue? · Finish or clear the current prompt to answer · Alt+J show · Esc cancel",
        ] {
            for draft in ["", "\n ⠋ 1s > model\n╰─ Draft"] {
                let pane = format!("Output\n\n  Esc Busy\n{hidden}{draft}\nPLUGIN");
                assert_eq!(observed_omp(&pane, "π ⠋ Task", true), Status::Waiting, "{pane}");
                assert_eq!(observed_omp(&pane, "π: Task", true), Status::Waiting, "{pane}");
            }
            let resumed = format!("{hidden}\n\n  Esc New work\n ⠋ 2s > model\n╰─\nPLUGIN");
            assert_eq!(observed_omp(&resumed, "", true), Status::Running);
            let footer = format!(" pi > model\n╰─\n{hidden}");
            assert_eq!(observed_omp(&footer, "", true), Status::Idle);
            let draft = format!(" pi > model\n╰─ {hidden}\nPLUGIN");
            assert_eq!(observed_omp(&draft, "", true), Status::Idle);
        }
    }

    #[test]
    fn omp_draft_data_and_passive_retry_hints_do_not_report_activity_or_errors() {
        for draft in [
            " pi > model\n╰─ Error: Retry budget exhausted after 10 retries\n   Esc Working...\n   F5 to retry",
            "╭── pi > model ──╮\n│ Error: Retry budget exhausted after 10 retries │\n│ Esc Working... │\n╰─ F5 to retry ─╯",
            "────────────────────\n❯ Error: Retry budget exhausted after 10 retries\n  Esc Working...\n────────────────────\n pi > model",
            "────────────────────\n Error: Retry budget exhausted after 10 retries\n Esc Working...\n────────────────────\n pi > model",
            "❯ Error: Retry budget exhausted after 10 retries\n  Esc Working...\n pi > model",
            "▐ Error: Retry budget exhausted after 10 retries ▌\n▐ Esc Working... ▌\n pi > model",
            "▎ Error: Retry budget exhausted after 10 retries\n▎ Esc Working...\n pi > model",
            "❯ Draft\n  Error: Retry budget exhausted after 10 retries\n  Dismissed when you send your next message.\n  ⠋ 1s Working… [esc]",
        ] {
            assert_eq!(observed_omp(&format!("{draft}\nPLUGIN"), "", true), Status::Idle, "{draft}");
        }
        for hint in [
            "F5 to retry",
            "Ctrl+R to retry",
            "q to retry",
            "F5\n to retry",
        ] {
            let pane = format!("Output\n\n  {hint}\n╰─\nPLUGIN");
            assert_eq!(observed_omp(&pane, "", true), Status::Idle, "{hint}");
        }
    }

    #[test]
    fn omp_attachment_cards_do_not_hide_activity_or_turn_preview_data_into_state() {
        let card = "╭── 📄 #1 ───╮\n│  Esc Worki…│\n│⠋ 1s > not …│\n│Error: Retr…│\n│PASTE 000 x…│\n╰ +143 lines ╯";
        for (prefix, expected) in [
            ("Output\n\n  ⎋ Any label\n", Status::Running),
            ("", Status::Idle),
        ] {
            let pane = format!("{prefix}{card}\n╰─ 📄 #1\nPLUGIN_A\nPLUGIN_B\nPLUGIN_C");
            assert_eq!(observed_omp(&pane, "", true), expected, "{pane}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn omp_configured_rules_keep_original_draft_input_and_authoritative_nonmatches() {
        const PROFILE: &str = "omp-configured-observation-test";
        let _registry = super::super::status_rules::ProfileRegistryGuard::take(PROFILE);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("omp".to_owned())
            .or_default()
            .status_rules = vec![crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Waiting,
            contains: Some("DEPLOY".to_owned()),
            regex: None,
        }];
        super::super::status_rules::install_from_config(PROFILE, &config);
        for (draft, expected) in [
            ("DEPLOY", Status::Waiting),
            ("different draft", Status::Idle),
        ] {
            let pane = format!("Output\n\n  Esc Busy\n ⠋ 1s > model\n╰─ {draft}\nPLUGIN");
            let detection = DetectionPlan::for_manifest(PROFILE, "omp", "omp")
                .expect("omp has a manifest")
                .detect(&pane, &Observation::new("π ⠋ Task", None, true));
            assert_eq!(detection.status, Some(expected));
        }
    }

    #[test]
    fn hook_only_registry_ignores_unrelated_live_spinner() {
        for agent in ["kiro", "kimi"] {
            let Some(definition) = crate::agents::get_agent(agent) else {
                continue;
            };
            assert_eq!(
                (definition.detect_status)("✶ Working… (4s · ↓ 88 tokens)"),
                Status::Idle,
                "{agent}",
            );
        }
    }

    #[test]
    fn named_profile_and_direct_ansi_entrypoints_keep_their_boundaries() {
        for (profile, tool, pane, expected) in [
            ("unknown-tool-without-rules", "unknown_tool", "Processing ⠋", Status::Idle),
            ("ansi-dispatch-without-rules", "opencode", "\x1b[38;2;39;62;94m⬝⬝⬝⬝⬝⬝⬝⬝\x1b[0m  \x1b[38;2;238;238;238mesc \x1b[38;2;128;128;128minterrupt\x1b[0m", Status::Running),
            ("ansi-dispatch-without-rules", "opencode", "\x1b[38;2;255;255;255m⠋\x1b[0m generating", Status::Running),
        ] {
            assert_eq!(detect_status_from_content_in(profile, pane, tool), expected);
        }
        let pane = "\x1b[38;5;174m✶\x1b[39m \x1b[38;5;180mWorking…\x1b[38;5;174m \x1b[38;5;246m(4s · ↓\x1b[39m \x1b[38;5;246m88 tokens)\x1b[39m\n\x1b[39m  \x1b[38;5;246mesc\x1b[39m \x1b[38;5;246mto\x1b[39m \x1b[38;5;246minterrupt\x1b[39m";
        assert_eq!(detect_claude_status(pane), Status::Running);
    }

    #[test]
    fn antigravity_reads_dialogs_and_the_running_footer_over_quoted_prose() {
        let rule = "\u{2500}".repeat(8);
        let quoted = "Also: \u{2191}/\u{2193} Navigate \u{b7} enter Confirm, approval required, ctrl+k approve, esc to cancel, (y/n)";
        let detect_agy = |screen: &str| {
            let clean = strip_ansi(screen);
            let d = super::super::detect::detect(
                "antigravity",
                &clean,
                &Observation::new("", None, true),
            )
            .expect("antigravity has a manifest");
            (d.rule, d.status, d.mode.map(str::to_owned))
        };
        let composer = |footer: &str| {
            format!("{quoted}\n{rule}\n>\n{rule} ctx 54% \u{2500}\u{2500}\n{footer}")
        };
        let run_command = "\
Run this command?
> 1. Yes, run command
  4. No, cancel
  \u{2191}/\u{2193} Navigate \u{b7} tab Amend \u{b7} ctrl+g edit/expand command
esc to cancel                    Gemini 3.1 Pro \u{b7} low";
        let subagent_approval = format!(
            " \u{2503} writer needs approval for Bash\n \u{2503} ctrl+k approve \u{b7} alt+j manage\n{rule}\n>\n{rule}\n  \u{25cf} Agent(writer: File Writer)  Blocked \u{b7} Bash \u{b7} 1s\n{rule}\n? for shortcuts"
        );

        for (screen, want) in [
            (
                run_command.to_string(),
                ("dialog_hint", Some(Status::Waiting), None),
            ),
            (
                subagent_approval,
                ("approval_required", Some(Status::Waiting), None),
            ),
            (
                composer(
                    "esc to cancel   auto \u{b7} Orchestrator \u{b7} Gemini 4 Carbon \u{b7} high",
                ),
                (
                    "composer_cancel_hint",
                    Some(Status::Running),
                    Some("auto".to_string()),
                ),
            ),
            (
                composer("? for shortcuts   plan \u{b7} Gemini 4 Neon \u{b7} high"),
                ("no_rule", Some(Status::Idle), Some("plan".to_string())),
            ),
        ] {
            assert_eq!(detect_agy(&screen), want, "{screen}");
        }
    }
}
