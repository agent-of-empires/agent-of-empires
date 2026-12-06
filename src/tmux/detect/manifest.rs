//! Manifest schema, compilation, and evaluation.

use serde::Deserialize;

use super::region::{InputBox, Marker, Region, Screen};
use crate::session::Status;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RawRule {
    /// Empty for a shared template, which is named by its table key.
    #[serde(default)]
    pub(super) id: String,
    /// A `shared.toml` template: scalars here win, lists concatenate.
    #[serde(default)]
    pub(super) extends: Option<String>,
    #[serde(default)]
    pub(super) state: Option<String>,
    #[serde(default)]
    pub(super) priority: i32,
    #[serde(default)]
    pub(super) region: Option<String>,
    /// Read off the state's own chrome; published without waiting for a second poll.
    #[serde(default)]
    pub(super) visible: bool,
    /// An agent-owned viewer (pager, picker): the last known status stands.
    #[serde(default)]
    pub(super) skip_state_update: bool,
    /// For `hook` rules: past this age the rule cannot fire.
    #[serde(default)]
    pub(super) max_age_secs: Option<u64>,
    /// Among positional peers of equal priority, the lowest match on screen wins
    /// (for agents whose markers stack).
    #[serde(default)]
    pub(super) positional: bool,
    /// Join up to this many lines, for a marker a narrow pane wraps.
    #[serde(default = "one")]
    pub(super) wrap: usize,
    /// How far above the bottom the match may sit, for wrapped rules whose region
    /// is one line deeper.
    #[serde(default)]
    pub(super) max_position: Option<usize>,
    #[serde(flatten)]
    pub(super) matcher: RawMatcher,
}

/// Match forms; all that are set must hold.
#[derive(Debug, Default, Clone, Deserialize)]
pub(super) struct RawMatcher {
    /// Case-insensitive substrings, all of which must appear.
    #[serde(default)]
    pub(super) contains: Vec<String>,
    /// Case-insensitive substrings, at least one of which must appear.
    #[serde(default)]
    pub(super) contains_any: Vec<String>,
    /// Regexes over the region text, all of which must match.
    #[serde(default)]
    pub(super) regex: Vec<String>,
    /// Per-line regexes; each must match some line.
    #[serde(default)]
    pub(super) line_regex: Vec<String>,
    /// One line matching every `regex` and no `not_regex`.
    #[serde(default)]
    pub(super) line: Option<RawLineClause>,
    /// At least one clause must match.
    #[serde(default)]
    pub(super) any: Vec<RawMatcher>,
    /// Every clause must match.
    #[serde(default)]
    pub(super) all: Vec<RawMatcher>,
    /// No clause may match.
    #[serde(default)]
    pub(super) not: Vec<RawMatcher>,
    /// For `region = "hook"`: the status the hook file must carry.
    #[serde(default)]
    pub(super) hook_status: Option<String>,
    /// Evaluate this clause against a different region than the rule's own.
    #[serde(default)]
    pub(super) region: Option<String>,
    /// The `line_regex` patterns must match at least this many distinct lines.
    #[serde(default)]
    pub(super) min_lines: Option<usize>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub(super) struct RawLineClause {
    #[serde(default)]
    pub(super) regex: Vec<String>,
    #[serde(default)]
    pub(super) not_regex: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawMarker {
    #[serde(default)]
    pub(super) line_regex: Vec<String>,
    #[serde(default)]
    pub(super) contains: Vec<String>,
    #[serde(default = "one")]
    pub(super) occurrence: usize,
    #[serde(default)]
    pub(super) max_depth: Option<usize>,
    #[serde(default = "one")]
    pub(super) wrap: usize,
    #[serde(default)]
    pub(super) strip_prefix: Option<String>,
    #[serde(default)]
    pub(super) absent_is_whole: bool,
}

fn one() -> usize {
    1
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    id: String,
    #[serde(default)]
    markers: std::collections::HashMap<String, RawMarker>,
    /// Lines starting the agent's live area (`from_prompt_marker`).
    #[serde(default)]
    prompt_marker: Vec<String>,
    /// The agent's input box, for [`super::input_line`].
    #[serde(default)]
    input_line: Option<RawInputLine>,
    /// The agent's input box geometry, for `Region::AboveInputBox` and `Region::PromptBoxBody`.
    #[serde(default)]
    input_box: Option<RawInputBox>,
    /// The agent's mode line under its input box, for [`Manifest::mode_label`].
    #[serde(default)]
    mode: Option<RawMode>,
    rules: Vec<RawRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMode {
    /// Matched against each trimmed row below the input box; its `label` group is the mode,
    /// and an optional `short` group names it briefly.
    line: String,
    /// The agent's own key hint on the mode row, after the label, which a Client may hide.
    #[serde(default)]
    hint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInputLine {
    /// Matches the plain text of the row the person types on, from column 0 to where typing starts.
    prompt: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInputBox {
    /// Matches the prompt glyph at the start of a line (anchored implicitly); the rest of the line is the typed text.
    prompt: String,
    /// Matched against the trimmed line; matching lines are skipped above the box.
    #[serde(default)]
    chrome: Vec<String>,
}

/// A compiled matcher: regexes compiled once, substrings pre-lowered.
pub(super) struct MatchContext<'a> {
    pub(super) screen: &'a Screen<'a>,
    pub(super) prompt_marker: &'a [regex::Regex],
    pub(super) input_box: Option<&'a InputBox>,
    pub(super) markers: &'a std::collections::HashMap<String, Marker>,
}

pub(super) struct Matcher {
    region: Option<Region>,
    min_lines: Option<usize>,
    contains: Vec<String>,
    contains_any: Vec<String>,
    regex: Vec<regex::Regex>,
    line_regex: Vec<regex::Regex>,
    line: Option<(Vec<regex::Regex>, Vec<regex::Regex>)>,
    any: Vec<Matcher>,
    all: Vec<Matcher>,
    not: Vec<Matcher>,
    hook_status: Option<Status>,
}

pub(super) struct Rule {
    pub(super) id: String,
    pub(super) positional: bool,
    pub(super) wrap: usize,
    max_position: Option<usize>,
    pub(super) state: Option<Status>,
    pub(super) priority: i32,
    pub(super) region: Region,
    pub(super) visible: bool,
    pub(super) skip_state_update: bool,
    pub(super) max_age: Option<std::time::Duration>,
    matcher: Matcher,
    pub(super) is_hook: bool,
}

pub(super) struct Manifest {
    pub(super) id: String,
    prompt_marker: Vec<regex::Regex>,
    markers: std::collections::HashMap<String, Marker>,
    /// Sorted by descending priority, so evaluation stops at the first match.
    pub(super) rules: Vec<Rule>,
    pub(super) input_line: Option<regex::Regex>,
    pub(super) input_box: Option<InputBox>,
    mode: Option<Mode>,
}

#[derive(Debug)]
struct Mode {
    line: regex::Regex,
    hint: Option<regex::Regex>,
}

/// The live mode row, with spans in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeLine<'a> {
    /// Index into the screen's lines.
    pub row: usize,
    pub label: &'a str,
    /// The `short` group, or the label when the manifest declares none.
    pub short: &'a str,
    pub start: usize,
    pub len: usize,
    /// `(start, len)` of the declared hint; `None` when it isn't on the row.
    pub hint: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy)]
pub struct HookObservation {
    pub status: Status,
    pub age: Option<std::time::Duration>,
}

fn parse_status(raw: &str) -> Option<Status> {
    Some(match raw {
        "idle" => Status::Idle,
        "running" => Status::Running,
        "waiting" => Status::Waiting,
        "error" => Status::Error,
        _ => return None,
    })
}

impl Matcher {
    fn compile(raw: &RawMatcher, rule_id: &str, evidence_names: &[&str]) -> anyhow::Result<Self> {
        let compile_all = |patterns: &[String]| -> anyhow::Result<Vec<regex::Regex>> {
            patterns
                .iter()
                .map(|p| {
                    regex::Regex::new(p)
                        .map_err(|e| anyhow::anyhow!("rule {rule_id}: invalid regex {p:?}: {e}"))
                })
                .collect()
        };
        Ok(Self {
            region: match &raw.region {
                Some(r) => Some(Region::parse(r, evidence_names).ok_or_else(|| {
                    anyhow::anyhow!("rule {rule_id}: unknown clause region {r:?}")
                })?),
                None => None,
            },
            min_lines: raw.min_lines,
            contains: raw.contains.iter().map(|c| c.to_lowercase()).collect(),
            contains_any: raw.contains_any.iter().map(|c| c.to_lowercase()).collect(),
            regex: compile_all(&raw.regex)?,
            line_regex: compile_all(&raw.line_regex)?,
            line: match &raw.line {
                Some(clause) => {
                    Some((compile_all(&clause.regex)?, compile_all(&clause.not_regex)?))
                }
                None => None,
            },
            any: raw
                .any
                .iter()
                .map(|m| Matcher::compile(m, rule_id, evidence_names))
                .collect::<anyhow::Result<_>>()?,
            all: raw
                .all
                .iter()
                .map(|m| Matcher::compile(m, rule_id, evidence_names))
                .collect::<anyhow::Result<_>>()?,
            not: raw
                .not
                .iter()
                .map(|m| Matcher::compile(m, rule_id, evidence_names))
                .collect::<anyhow::Result<_>>()?,
            hook_status: match &raw.hook_status {
                Some(s) => {
                    Some(parse_status(s).ok_or_else(|| {
                        anyhow::anyhow!("rule {rule_id}: unknown hook_status {s:?}")
                    })?)
                }
                None => None,
            },
        })
    }

    fn uses_input_box(&self) -> bool {
        self.region.is_some_and(Region::needs_input_box)
            || self
                .any
                .iter()
                .chain(&self.all)
                .chain(&self.not)
                .any(Matcher::uses_input_box)
    }

    fn matches(&self, text: &str, lower: &str, ctx: &MatchContext) -> bool {
        match self.region {
            Some(region) => {
                let sliced =
                    ctx.screen
                        .region_text(region, ctx.prompt_marker, ctx.input_box, ctx.markers);
                let lowered = sliced.to_lowercase();
                self.matches_in(&sliced, &lowered, ctx)
            }
            None => self.matches_in(text, lower, ctx),
        }
    }

    fn matches_in(&self, text: &str, lower: &str, ctx: &MatchContext) -> bool {
        self.contains.iter().all(|c| lower.contains(c.as_str()))
            && (self.contains_any.is_empty()
                || self.contains_any.iter().any(|c| lower.contains(c.as_str())))
            && self.regex.iter().all(|r| r.is_match(text))
            && self.line_regex.iter().all(|r| {
                let hits = text.lines().filter(|line| r.is_match(line)).count();
                hits >= self.min_lines.unwrap_or(1)
            })
            && self.line.as_ref().is_none_or(|(want, reject)| {
                text.lines().any(|line| {
                    want.iter().all(|r| r.is_match(line))
                        && !reject.iter().any(|r| r.is_match(line))
                })
            })
            && (self.any.is_empty() || self.any.iter().any(|m| m.matches(text, lower, ctx)))
            && self.all.iter().all(|m| m.matches(text, lower, ctx))
            && !self.not.iter().any(|m| m.matches(text, lower, ctx))
    }
}

impl Rule {
    fn compile(raw: RawRule, evidence_names: &[&str]) -> anyhow::Result<Self> {
        let region_name = raw.region.clone().ok_or_else(|| {
            anyhow::anyhow!("rule {}: no region, and no template gave one", raw.id)
        })?;
        let is_hook = region_name == "hook";
        let region = if is_hook {
            Region::WholeRecent
        } else {
            Region::parse(&region_name, evidence_names).ok_or_else(|| {
                anyhow::anyhow!("rule {}: unknown region {:?}", raw.id, region_name)
            })?
        };
        let state = match &raw.state {
            Some(s) => Some(
                parse_status(s)
                    .ok_or_else(|| anyhow::anyhow!("rule {}: unknown state {:?}", raw.id, s))?,
            ),
            None => None,
        };
        if state.is_none() && !raw.skip_state_update {
            anyhow::bail!("rule {}: needs a state or skip_state_update", raw.id);
        }
        let matcher = Matcher::compile(&raw.matcher, &raw.id, evidence_names)?;
        Ok(Self {
            id: raw.id,
            positional: raw.positional,
            wrap: raw.wrap.max(1),
            max_position: raw.max_position,
            state,
            priority: raw.priority,
            region,
            visible: raw.visible,
            skip_state_update: raw.skip_state_update,
            max_age: raw.max_age_secs.map(std::time::Duration::from_secs),
            matcher,
            is_hook,
        })
    }

    fn uses_input_box(&self) -> bool {
        self.region.needs_input_box() || self.matcher.uses_input_box()
    }

    fn matches(
        &self,
        screen: &Screen,
        hook: Option<HookObservation>,
        prompt_marker: &[regex::Regex],
        input_box: Option<&InputBox>,
        markers: &std::collections::HashMap<String, Marker>,
    ) -> bool {
        let ctx = MatchContext {
            screen,
            prompt_marker,
            input_box,
            markers,
        };
        if self.is_hook {
            let Some(hook) = hook else {
                return false;
            };
            if self.matcher.hook_status != Some(hook.status) {
                return false;
            }
            // A stale hook write is not evidence: the terminating hook can be lost.
            let fresh = match (self.max_age, hook.age) {
                (Some(max), Some(age)) => age < max,
                // An unreadable mtime is missing evidence, not staleness.
                (Some(_), None) => true,
                (None, _) => true,
            };
            return fresh && self.matcher.matches("", "", &ctx);
        }
        let text = screen.region_text(self.region, prompt_marker, input_box, markers);
        if text.is_empty() {
            return false;
        }
        let lower = text.to_lowercase();
        self.matcher.matches(&text, &lower, &ctx)
    }
}

const SHARED_TEMPLATES: &str = include_str!("manifests/shared.toml");

#[derive(Debug, Deserialize)]
struct RawTemplates {
    templates: std::collections::HashMap<String, RawRule>,
}

impl RawRule {
    /// Fold a template in: scalars set here win, lists concatenate.
    fn inherit(&mut self, base: &RawRule) {
        self.state = self.state.take().or_else(|| base.state.clone());
        self.region = self.region.take().or_else(|| base.region.clone());
        self.visible |= base.visible;
        self.skip_state_update |= base.skip_state_update;
        self.positional |= base.positional;
        self.max_age_secs = self.max_age_secs.or(base.max_age_secs);
        self.max_position = self.max_position.or(base.max_position);
        if self.wrap == 1 {
            self.wrap = base.wrap;
        }
        self.matcher.inherit(&base.matcher);
    }
}

impl RawMatcher {
    fn inherit(&mut self, base: &RawMatcher) {
        self.contains.extend(base.contains.iter().cloned());
        self.contains_any.extend(base.contains_any.iter().cloned());
        self.regex.extend(base.regex.iter().cloned());
        self.line_regex.extend(base.line_regex.iter().cloned());
        self.not.extend(base.not.iter().cloned());
        self.all.extend(base.all.iter().cloned());
        self.any.extend(base.any.iter().cloned());
        if self.line.is_none() {
            self.line = base.line.clone();
        }
        self.hook_status = self.hook_status.take().or_else(|| base.hook_status.clone());
        self.min_lines = self.min_lines.or(base.min_lines);
    }
}

/// Hook rules shared by every agent. They rank below live-chrome screen rules
/// and above guesses; a manifest overrides one by reusing its id.
const SHARED_HOOK_RULES: &str = r#"
# A `waiting` write speaks only for a capture with nothing in it.
#
# Several agents write `waiting` the moment a prompt appears, and
# Esc-cancelling that prompt fires no clearing hook, so the file sticks on
# `waiting` until the next turn (#2937). The screen releases it: a prompt still
# up matches a blocking-prompt rule, a parked pane matches an idle one, and an
# unrecognised pane is still better evidence than a write nothing will clear,
# so it falls to the default. The write speaks for the one case the screen
# cannot, a capture that came back empty.
#
# Only one hook rule can fire for a given write, so the ranking among the hook
# rules is inert; every number here is a ranking against the screen.
[[rules]]
id = "hook_waiting"
state = "waiting"
priority = 240
region = "hook"
hook_status = "waiting"
not = [{ region = "whole_recent", regex = ['\S'] }]

# Younger than the poll's own settling time: a turn that has just started
# still shows the previous turn's parked chrome.
[[rules]]
id = "hook_running_fresh"
state = "running"
priority = 600
region = "hook"
hook_status = "running"
max_age_secs = 30

# Older than that, it still beats no evidence at all, but positive parked
# evidence on screen wins. Bounded, because a turn that ends on a tool result
# fires no terminating hook and an unbounded write then outranks every later
# capture for the life of the session.
[[rules]]
id = "hook_running_standing"
state = "running"
priority = 400
region = "hook"
hook_status = "running"
max_age_secs = 900

[[rules]]
id = "hook_idle"
state = "idle"
priority = 300
region = "hook"
hook_status = "idle"

[[rules]]
id = "hook_error"
state = "error"
priority = 300
region = "hook"
hook_status = "error"
"#;

impl Rule {
    /// Match height above the region's bottom (bottom line = 1).
    fn match_position(
        &self,
        screen: &Screen,
        prompt_marker: &[regex::Regex],
        input_box: Option<&InputBox>,
        markers: &std::collections::HashMap<String, Marker>,
    ) -> Option<usize> {
        let text = screen.region_text(self.region, prompt_marker, input_box, markers);
        let lines: Vec<&str> = text.lines().collect();
        let ctx = MatchContext {
            screen,
            prompt_marker,
            input_box,
            markers,
        };
        (0..lines.len()).rev().find_map(|idx| {
            let start = idx + 1 - self.wrap.min(idx + 1);
            // Newline-joined so `line_regex` still sees individual lines.
            let window = lines[start..=idx].join("\n");
            let lower = window.to_lowercase();
            let position = lines.len() - idx + screen.region_bottom_offset(self.region);
            (self.max_position.is_none_or(|max| position <= max)
                && self.matcher.matches(&window, &lower, &ctx))
            .then_some(position)
        })
    }
}

impl Manifest {
    /// Whether a rule other than a hook or the title can report idle from the screen.
    pub(super) fn screen_can_read_idle(&self) -> bool {
        self.rules.iter().any(|rule| {
            rule.state == Some(Status::Idle)
                && !rule.skip_state_update
                && !rule.is_hook
                && !matches!(rule.region, Region::OscTitle)
        })
    }

    /// Ages at which a hook rule stops matching (`age < max`).
    pub(super) fn hook_age_bounds(&self) -> impl Iterator<Item = std::time::Duration> + '_ {
        self.rules
            .iter()
            .filter(|rule| rule.is_hook)
            .filter_map(|rule| rule.max_age)
    }

    /// The agent's mode, read below the live input box's closing rule. The box is the last line
    /// matching its prompt, so a mode line in the scrollback is not read, and the rule bounds a
    /// multiline draft, so a draft line is not read either. The rule starts at column 0, where
    /// typed rows are indented.
    pub(super) fn declares_mode(&self) -> bool {
        self.mode.is_some()
    }

    pub(super) fn mode_label<'a>(&self, screen: &'a str) -> Option<&'a str> {
        self.mode_line(screen).map(|mode| mode.label)
    }

    /// [`Self::mode_label`] with where it sits.
    pub(super) fn mode_line<'a>(&self, screen: &'a str) -> Option<ModeLine<'a>> {
        use unicode_width::UnicodeWidthStr;
        let mode = self.mode.as_ref()?;
        let prompt = &self.input_box.as_ref()?.prompt;
        let lines: Vec<&str> = screen.lines().collect();
        let box_row = lines.iter().rposition(|line| prompt.is_match(line))?;
        let rule_row = box_row
            + 1
            + lines[box_row + 1..]
                .iter()
                .position(|line| super::region::line_is_horizontal_rule(line.trim_end()))?;
        lines
            .iter()
            .enumerate()
            .skip(rule_row + 1)
            .find_map(|(row, line)| {
                let lead = line.len() - line.trim_start().len();
                let captures = mode.line.captures(line.trim())?;
                let group = captures.name("label")?;
                let label = group.as_str().trim();
                if label.is_empty() {
                    return None;
                }
                let at = lead
                    + group.start()
                    + (group.as_str().len() - group.as_str().trim_start().len());
                let end = at + label.len();
                let cells = |bytes: usize| line[..bytes].width();
                let short = captures
                    .name("short")
                    .map(|m| m.as_str().trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(label);
                let hint = mode.hint.as_ref().and_then(|hint| {
                    let found = hint.find(&line[end..])?.range();
                    let (from, to) = (end + found.start, end + found.end);
                    Some((cells(from), line[from..to].width()))
                });
                Some(ModeLine {
                    row,
                    label,
                    short,
                    start: cells(at),
                    len: label.width(),
                    hint,
                })
            })
    }

    pub(super) fn parse(source: &str, evidence_names: &[&str]) -> anyhow::Result<Self> {
        let mut raw: RawManifest = toml::from_str(source)?;
        let templates: RawTemplates = toml::from_str(SHARED_TEMPLATES)?;
        for rule in &mut raw.rules {
            let Some(name) = rule.extends.clone() else {
                continue;
            };
            let base = templates.templates.get(&name).ok_or_else(|| {
                anyhow::anyhow!("rule {}: no shared template named {name:?}", rule.id)
            })?;
            rule.inherit(base);
        }
        let shared: RawManifest = toml::from_str(&format!("id = \"shared\"\n{SHARED_HOOK_RULES}"))?;
        let declared: std::collections::HashSet<&str> =
            raw.rules.iter().map(|r| r.id.as_str()).collect();
        let inherited: Vec<RawRule> = shared
            .rules
            .into_iter()
            .filter(|r| !declared.contains(r.id.as_str()))
            .collect();
        let mut rules = raw
            .rules
            .into_iter()
            .chain(inherited)
            .map(|rule| Rule::compile(rule, evidence_names))
            .collect::<anyhow::Result<Vec<_>>>()?;
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.priority));
        let prompt_marker = raw
            .prompt_marker
            .iter()
            .map(|p| {
                regex::Regex::new(p)
                    .map_err(|e| anyhow::anyhow!("prompt_marker {p:?} is not a valid regex: {e}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let markers = raw
            .markers
            .into_iter()
            .map(|(name, m)| {
                Ok((
                    name.clone(),
                    Marker {
                        line_regex: m
                            .line_regex
                            .iter()
                            .map(|p| {
                                regex::Regex::new(p).map_err(|e| {
                                    anyhow::anyhow!("marker {name}: invalid regex {p:?}: {e}")
                                })
                            })
                            .collect::<anyhow::Result<Vec<_>>>()?,
                        contains: m.contains.iter().map(|c| c.to_lowercase()).collect(),
                        occurrence: m.occurrence.max(1),
                        max_depth: m.max_depth,
                        wrap: m.wrap.max(1),
                        strip_prefix: m.strip_prefix,
                        absent_is_whole: m.absent_is_whole,
                    },
                ))
            })
            .collect::<anyhow::Result<std::collections::HashMap<_, _>>>()?;
        let input_line = raw
            .input_line
            .map(|line| {
                regex::Regex::new(&line.prompt).map_err(|e| {
                    anyhow::anyhow!(
                        "input_line prompt {:?} is not a valid regex: {e}",
                        line.prompt
                    )
                })
            })
            .transpose()?;
        let input_box = raw
            .input_box
            .map(|geometry| {
                let compile = |what: &str, p: &str| {
                    regex::Regex::new(p).map_err(|e| {
                        anyhow::anyhow!("input_box {what} {p:?} is not a valid regex: {e}")
                    })
                };
                let prompt =
                    regex::Regex::new(&format!("^(?:{})", geometry.prompt)).map_err(|e| {
                        anyhow::anyhow!(
                            "input_box prompt {:?} is not a valid regex: {e}",
                            geometry.prompt
                        )
                    })?;
                if prompt.is_match("") {
                    anyhow::bail!(
                        "input_box prompt {:?} must not match an empty line",
                        geometry.prompt
                    );
                }
                Ok::<_, anyhow::Error>(InputBox {
                    prompt,
                    chrome: geometry
                        .chrome
                        .iter()
                        .map(|p| compile("chrome", p))
                        .collect::<anyhow::Result<_>>()?,
                })
            })
            .transpose()?;
        let mode = raw
            .mode
            .map(|mode| {
                let re = regex::Regex::new(&mode.line).map_err(|e| {
                    anyhow::anyhow!("mode line {:?} is not a valid regex: {e}", mode.line)
                })?;
                if !re.capture_names().any(|name| name == Some("label")) {
                    anyhow::bail!("mode line {:?} has no `label` group", mode.line);
                }
                if input_box.is_none() {
                    anyhow::bail!(
                        "[mode] reads below the input box, but the manifest has no [input_box]"
                    );
                }
                let hint = mode
                    .hint
                    .map(|hint| {
                        regex::Regex::new(&hint).map_err(|e| {
                            anyhow::anyhow!("mode hint {hint:?} is not a valid regex: {e}")
                        })
                    })
                    .transpose()?;
                Ok(Mode { line: re, hint })
            })
            .transpose()?;
        if input_box.is_none() {
            if let Some(rule) = rules.iter().find(|rule| rule.uses_input_box()) {
                anyhow::bail!(
                    "rule {}: uses an input box region, but the manifest has no [input_box]",
                    rule.id
                );
            }
        }
        Ok(Self {
            id: raw.id,
            prompt_marker,
            markers,
            rules,
            input_line,
            input_box,
            mode,
        })
    }

    #[cfg(test)]
    pub(super) fn rule(&self, id: &str) -> Option<&Rule> {
        self.rules.iter().find(|r| r.id == id)
    }

    #[cfg(test)]
    pub(super) fn rule_matches(
        &self,
        id: &str,
        screen: &Screen,
        hook: Option<HookObservation>,
    ) -> bool {
        self.rule(id).is_some_and(|r| {
            r.matches(
                screen,
                hook,
                &self.prompt_marker,
                self.input_box.as_ref(),
                &self.markers,
            )
        })
    }

    /// The deciding rule: descending priority; positional peers of equal priority
    /// are evaluated together and the lowest match wins.
    pub(super) fn evaluate(&self, screen: &Screen, hook: Option<HookObservation>) -> Option<&Rule> {
        let mut i = 0;
        while i < self.rules.len() {
            let rule = &self.rules[i];
            if !rule.positional {
                if rule.matches(
                    screen,
                    hook,
                    &self.prompt_marker,
                    self.input_box.as_ref(),
                    &self.markers,
                ) {
                    return Some(rule);
                }
                i += 1;
                continue;
            }
            let group_end = self.rules[i..]
                .iter()
                .position(|r| !r.positional || r.priority != rule.priority)
                .map_or(self.rules.len(), |offset| i + offset);
            let winner = self.rules[i..group_end]
                .iter()
                .filter_map(|r| {
                    r.match_position(
                        screen,
                        &self.prompt_marker,
                        self.input_box.as_ref(),
                        &self.markers,
                    )
                    .map(|pos| (pos, r))
                })
                .min_by_key(|(pos, _)| *pos)
                .map(|(_, r)| r);
            if winner.is_some() {
                return winner;
            }
            i = group_end;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::region::{Evidence, Rows};
    use super::*;

    #[test]
    fn evidence_regions_resolve_nested_overrides_and_reject_undeclared_names() {
        let source = r#"
id = "test"
[[rules]]
id = "nested"
state = "waiting"
priority = 1000
region = "evidence(primary)"
contains = ["ready"]
all = [{ any = [{ region = "evidence(secondary)", contains = ["confirm"] }] }]
not = [{ region = "evidence(secondary)", contains = ["cancel"] }]
"#;
        let manifest = Manifest::parse(source, &["primary", "secondary"]).unwrap();
        let evidence = [
            Evidence {
                text: "ready",
                bottom_offset: 0,
                diagnostic: None,
            },
            Evidence {
                text: "confirm",
                bottom_offset: 0,
                diagnostic: None,
            },
        ];
        let screen = Screen::new(Rows::new("unrelated"), "", &evidence);
        assert_eq!(manifest.evaluate(&screen, None).unwrap().id, "nested");

        let evidence = [
            evidence[0],
            Evidence {
                text: "confirm cancel",
                bottom_offset: 0,
                diagnostic: None,
            },
        ];
        let screen = Screen::new(Rows::new("unrelated"), "", &evidence);
        assert!(manifest.evaluate(&screen, None).is_none());

        for names in [&[][..], &["primary"][..], &["secondary"][..]] {
            assert!(Manifest::parse(source, names).is_err(), "{names:?}");
        }
    }

    #[test]
    fn input_box_regions_require_an_input_box_table() {
        for region in ["last_non_empty_above_prompt_box", "prompt_box_body"] {
            let direct = format!(
                "id = \"t\"\n[[rules]]\nid = \"r\"\nstate = \"idle\"\npriority = 1\nregion = \"{region}\"\ncontains = [\"x\"]\n"
            );
            let nested = format!(
                "id = \"t\"\n[[rules]]\nid = \"r\"\nstate = \"idle\"\npriority = 1\nregion = \"whole_recent\"\nall = [{{ region = \"{region}\", contains = [\"x\"] }}]\n"
            );
            for source in [direct, nested] {
                let err = Manifest::parse(&source, &[])
                    .err()
                    .expect("must not compile");
                assert!(err.to_string().contains("[input_box]"), "{region}: {err}");
                let boxed = source.replacen(
                    "id = \"t\"\n",
                    "id = \"t\"\n[input_box]\nprompt = '^>'\n",
                    1,
                );
                Manifest::parse(&boxed, &[]).expect("compiles with [input_box]");
            }
        }
    }

    #[test]
    fn input_box_prompt_is_anchored_by_construction_and_non_empty() {
        let parse = |prompt: &str| {
            Manifest::parse(
                &format!("id = \"t\"\nrules = []\n[input_box]\nprompt = '{prompt}'\n"),
                &[],
            )
        };
        for prompt in ["^", r"^\s*", r"\s*", ""] {
            let err = parse(prompt).err().expect("must not compile");
            assert!(err.to_string().contains("empty line"), "{prompt}: {err}");
        }
        let is_row = |prompt: &str, line: &str| {
            let manifest = parse(prompt).expect("compiles");
            manifest.input_box.expect("input_box").prompt.is_match(line)
        };
        for (prompt, line, expected) in [
            (">", "> hi", true),
            (">", "a > b", false),
            ("^>|x", "foo x", false),
            ("^>|x", "x foo", true),
            (r"(?i)^\s*>\s", "  > hi", true),
            (r"\A\s*>", "> hi", true),
            (r"\A\s*>", "a > b", false),
        ] {
            assert_eq!(is_row(prompt, line), expected, "{prompt} on {line:?}");
        }
        Manifest::parse(include_str!("manifests/claude.toml"), &[]).expect("claude manifest");
    }

    #[test]
    fn claude_chrome_regexes_classify_lines() {
        let manifest =
            Manifest::parse(include_str!("manifests/claude.toml"), &[]).expect("claude manifest");
        let input_box = manifest.input_box.as_ref().expect("claude input_box");
        for (line, expected) in [
            ("⎿ Tip: use /compact", true),
            ("⎿ no hint here", false),
            ("Tip: not under a result", false),
            ("new task? /clear to save 40k tokens", true),
            ("not a new task? line", false),
            ("⏵⏵ bypass permissions on (shift+tab to cycle)", true),
            ("⏸ plan mode on", true),
            ("⏵⏵ accept edits", false),
            ("⏵ SHIFT+TAB to cycle", true),
            ("⏸ shift+tab to cycle", true),
            ("⏵ auto mode ON", true),
            ("⏵ done", false),
            ("✓ Update installed · Restart to apply", true),
            ("✔ Restart to finish the UPDATE", true),
            ("✓ installed update", true),
            ("✔ Update available", false),
            ("✓ Restart now", false),
            ("✓ updated", false),
            ("update installed, restart", false),
            ("● Done", false),
            ("", false),
        ] {
            let got = input_box.chrome.iter().any(|re| re.is_match(line));
            assert_eq!(got, expected, "{line:?}");
        }
    }

    #[test]
    fn claude_mode_is_read_from_the_footer_under_the_live_box() {
        let manifest =
            Manifest::parse(include_str!("manifests/claude.toml"), &[]).expect("claude manifest");
        let rule = "─".repeat(40);
        let live = |footer: &str| format!("● done\n{rule}\n❯ \n{rule}\n  {footer}");
        for (footer, expected) in [
            (
                "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
                Some("auto mode on"),
            ),
            (
                "⏵⏵ bypass permissions on · PR #444 · 1 monitor",
                Some("bypass permissions on"),
            ),
            (
                "⏵⏵ accept edits on (shift+tab to cycle)",
                Some("accept edits on"),
            ),
            ("⏸ plan mode on", Some("plan mode on")),
            (
                "⏸ manual mode on · ? for shortcuts · ← for agents",
                Some("manual mode on"),
            ),
            ("⏸ shift+tab to cycle", None),
            ("? for shortcuts", None),
        ] {
            assert_eq!(manifest.mode_label(&live(footer)), expected, "{footer:?}");
        }
        // An earlier box's footer, scrolled up above the live box, is not the live mode.
        let scrollback_only =
            format!("❯ old\n{rule}\n  ⏵⏵ auto mode on\n● later output\n{rule}\n❯ \n{rule}");
        assert_eq!(manifest.mode_label(&scrollback_only), None);
        // Draft rows shaped like a rule and a footer sit inside the box, above its closing rule,
        // which starts at column 0 where typed rows are indented.
        let draft = format!(
            "{rule}\n❯ Explain this footer:\n  ───────\n  ⏵⏵ bypass permissions on\n{rule}\n  ⏸ manual mode on"
        );
        assert_eq!(manifest.mode_label(&draft), Some("manual mode on"));
        assert_eq!(
            manifest.mode_label(&format!("{rule}\n❯ \n  ⏵⏵ auto mode on")),
            None,
            "no closing rule under the box"
        );
        assert_eq!(
            manifest.mode_label("  ⏵⏵ auto mode on"),
            None,
            "no input box on screen"
        );

        // (footer, label, short, start, len, hint) in cells; the footer is row 4, indented 2.
        for (footer, label, short, start, len, hint) in [
            (
                "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
                "auto mode on",
                "auto",
                5,
                12,
                Some((17, 21)),
            ),
            (
                "⏵⏵ auto mode on · 1 shell · shift+tab to cycle",
                "auto mode on",
                "auto",
                5,
                12,
                Some((27, 21)),
            ),
            // Wide glyphs before the hint take two cells each.
            (
                "⏵⏵ auto mode on · 漢字 · shift+tab to cycle",
                "auto mode on",
                "auto",
                5,
                12,
                Some((24, 21)),
            ),
            (
                "⏵⏵ bypass permissions on · PR #444 · 1 monitor",
                "bypass permissions on",
                "bypass permissions",
                5,
                21,
                None,
            ),
            ("⏸ plan mode on", "plan mode on", "plan", 4, 12, None),
        ] {
            assert_eq!(
                manifest.mode_line(&live(footer)),
                Some(ModeLine {
                    row: 4,
                    label,
                    short,
                    start,
                    len,
                    hint
                }),
                "{footer:?}"
            );
        }
        assert!(super::super::has_mode("claude"));
        assert!(!super::super::has_mode("codex"));
        let mut aliased = crate::session::Instance::new("aliased", "/tmp/aliased");
        aliased.tool = "wrapper".into();
        aliased.detect_as = "claude".into();
        assert!(super::super::has_mode(&aliased.input_line_tool()));
    }

    #[test]
    fn claude_mode_is_read_from_captured_panes() {
        let manifest =
            Manifest::parse(include_str!("manifests/claude.toml"), &[]).expect("claude manifest");
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/input-line");
        let manual = Some("manual mode on");
        let bypass = Some("bypass permissions on");
        for (fixture, want) in [
            ("empty-0s", manual),
            ("empty-repo-6", manual),
            ("empty-after-clear", manual),
            ("light-empty", manual),
            ("draft-single", manual),
            ("light-draft-single", manual),
            ("draft-cursor-mid", manual),
            ("draft-multi", manual),
            ("draft-blank-first", manual),
            ("draft-ends-bare-prompt", manual),
            ("draft-rule-line", manual),
            ("draft-wrapped", manual),
            ("draft-cursor-start", bypass),
            ("draft-cursor-start-2131", bypass),
            ("ghost-postturn", bypass),
            ("ghost-placeholder", bypass),
            ("ghost-postturn-one-char", bypass),
            ("ghost-placeholder-one-char", bypass),
            // The exit hint takes the footer's row.
            ("ghost-after-ctrl-c", None),
        ] {
            let capture = std::fs::read_to_string(format!("{fixtures}/claude-{fixture}.ans"))
                .unwrap_or_else(|e| panic!("{fixture}: {e}"));
            let screen = crate::tmux::utils::strip_ansi(&capture);
            assert_eq!(manifest.mode_label(&screen), want, "{fixture}");
            // Bypass footers print the hint in parentheses; manual ones print none.
            let hint = (want == bypass).then_some((26, 21));
            assert_eq!(
                manifest.mode_line(&screen).and_then(|mode| mode.hint),
                hint,
                "{fixture}"
            );
        }
    }

    #[test]
    fn a_mode_line_needs_a_valid_regex_a_label_group_and_an_input_box() {
        let with = |mode: &str, input_box: bool| {
            let input_box = if input_box {
                "[input_box]\nprompt = '>'\n"
            } else {
                ""
            };
            format!("id = \"t\"\nrules = []\n{input_box}[mode]\nline = '{mode}'\n")
        };
        assert!(Manifest::parse(&with("(?P<label>on)", true), &[]).is_ok());
        for (source, why) in [
            (with("(?P<label>on", true), "invalid regex"),
            (with("(on)", true), "no label group"),
            (with("(?P<label>on)", false), "no input box"),
            (
                format!("{}hint = '(x'\n", with("(?P<label>on)", true)),
                "invalid hint regex",
            ),
        ] {
            assert!(Manifest::parse(&source, &[]).is_err(), "{why}");
        }
    }
}
