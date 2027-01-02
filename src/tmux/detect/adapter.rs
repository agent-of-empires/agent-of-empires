//! Static surface adapters for manifest evaluation.

use std::hash::{DefaultHasher, Hash, Hasher};

use super::manifest::{Manifest, Rule};
use super::region::{Evidence, Region, Rows, Screen};
use super::Observation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureScope {
    Visible,
    History(usize),
}

impl CaptureScope {
    pub fn lines(self) -> usize {
        match self {
            Self::Visible => 0,
            Self::History(lines) => lines,
        }
    }

    /// A history capture is not interchangeable with the exact visible surface.
    pub fn can_reuse(self, captured_lines: usize) -> bool {
        match self {
            Self::Visible => captured_lines == 0,
            Self::History(lines) => captured_lines >= lines,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CapturePolicy {
    pub scope: CaptureScope,
    pub fetch_missing_title: bool,
    pub observe_ownership: bool,
}

pub(super) struct Evaluation<'m, 'a> {
    pub rule: &'m Rule,
    pub diagnostic: Option<&'a str>,
}

impl<'m, 'a> Evaluation<'m, 'a> {
    pub fn new(rule: &'m Rule, evidence: &[Evidence<'a>]) -> Self {
        let diagnostic = match rule.region {
            Region::Evidence(index)
                if rule.state == Some(crate::session::Status::Error) && !rule.skip_state_update =>
            {
                evidence.get(index).and_then(|evidence| evidence.diagnostic)
            }
            _ => None,
        };
        Self { rule, diagnostic }
    }
}

type EvaluateSurface =
    for<'m, 'a> fn(&'m Manifest, Rows<'a>, &Observation<'a>) -> Option<Evaluation<'m, 'a>>;

pub(super) struct Adapter {
    pub capture: CapturePolicy,
    pub evidence_names: &'static [&'static str],
    pub observation_token: fn(&Observation<'_>) -> Option<u64>,
    pub evaluate: EvaluateSurface,
    #[cfg(test)]
    pub rule_matches: fn(&Manifest, &str, Rows<'_>, &Observation<'_>) -> bool,
}

pub(super) static PLAIN: Adapter = Adapter {
    capture: CapturePolicy {
        scope: CaptureScope::History(50),
        fetch_missing_title: false,
        observe_ownership: false,
    },
    evidence_names: &[],
    observation_token: |_| None,
    evaluate: |manifest, rows, observation| {
        let mut screen = Screen::new(rows, observation.title, &[]);
        screen.title_unknown = observation.title_unknown;
        screen.screen_unknown = observation.screen_unknown;
        manifest
            .evaluate(&screen, observation.hook)
            .map(|rule| Evaluation::new(rule, &[]))
    },
    #[cfg(test)]
    rule_matches: |manifest, rule, rows, observation| {
        let screen = Screen::new(rows, observation.title, &[]);
        manifest.rule_matches(rule, &screen, observation.hook)
    },
};

/// [`PLAIN`] for declared rules that read the title, so a title change alone is evaluated.
pub(super) static TITLED: Adapter = Adapter {
    capture: CapturePolicy {
        fetch_missing_title: true,
        ..PLAIN.capture
    },
    evidence_names: PLAIN.evidence_names,
    observation_token: |observation| {
        let mut hasher = DefaultHasher::new();
        (observation.title, observation.title_unknown).hash(&mut hasher);
        Some(hasher.finish())
    },
    evaluate: PLAIN.evaluate,
    #[cfg(test)]
    rule_matches: PLAIN.rule_matches,
};
