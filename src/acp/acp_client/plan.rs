//! Agent plans: parsing bullet text into steps and mapping ACP plan status.

use crate::acp::agent_profiles::AgentProfile;
use crate::acp::aoe_meta::plan_proposal_of;
use crate::acp::state::{Plan, PlanStep, PlanStepStatus};

/// The plan markdown for the approval's plan viewer: the request's
/// `plan_proposal`, else the ExitPlanMode raw input. `args_preview` caps at
/// 16 KiB and truncated JSON no longer parses, so the raw input is read.
pub(super) fn approval_plan_text(
    profile: &AgentProfile,
    raw_input: Option<&serde_json::Value>,
    meta: &Option<agent_client_protocol::v1::schema::Meta>,
) -> Option<String> {
    if let Some(p) = plan_proposal_of(meta).filter(|p| !p.markdown.trim().is_empty()) {
        return Some(p.markdown);
    }
    if !profile.supports_exit_plan_mode {
        return None;
    }
    let plan = raw_input?.get("plan")?.as_str()?;
    if plan.trim().is_empty() {
        return None;
    }
    Some(plan.to_string())
}

/// `None` for text with no list items.
pub(super) fn plan_from_markdown(plan_text: &str) -> Option<Plan> {
    let steps = parse_plan_steps(plan_text);
    if steps.is_empty() {
        return None;
    }
    Some(Plan {
        plan_id: format!("plan-{}", crate::time::Timestamp::now().as_millis()),
        version: 1,
        steps,
    })
}

/// Each list item's first line becomes a step; code blocks never do.
/// Sub-bullets flatten in, since `PlanEntry` has no nesting field.
pub(super) fn parse_plan_steps(text: &str) -> Vec<PlanStep> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let mut titles = Vec::new();
    // One entry per open list item: its title so far, or `None` once the
    // first line has ended.
    let mut items: Vec<Option<String>> = Vec::new();
    for event in Parser::new(text) {
        let current = items.last_mut();
        match event {
            Event::Start(Tag::Item) => items.push(Some(String::new())),
            Event::End(TagEnd::Item) => {
                if let Some(Some(title)) = items.pop() {
                    titles.push(title);
                }
            }
            // `Vec<String>` parses as inline HTML; keep it as written.
            Event::Text(t) | Event::InlineHtml(t) => {
                if let Some(Some(title)) = current {
                    title.push_str(&t);
                }
            }
            Event::Code(t) => {
                if let Some(Some(title)) = current {
                    title.push_str(&format!("`{t}`"));
                }
            }
            // A heading that opens the item (`- ### Step`) is its title.
            Event::Start(Tag::Heading { .. }) if matches!(&current, Some(Some(t)) if t.is_empty()) =>
                {}
            // Inline markup keeps the line going; a break or any nested
            // block (sub-list, code block, second paragraph) ends it.
            Event::Start(
                Tag::Paragraph | Tag::Emphasis | Tag::Strong | Tag::Link { .. } | Tag::Image { .. },
            )
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Link | TagEnd::Image) => {}
            _ => {
                if let Some(slot @ Some(_)) = current {
                    titles.push(slot.take().unwrap_or_default());
                }
            }
        }
    }
    titles
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .enumerate()
        .map(|(i, title)| PlanStep {
            id: format!("step-{i}"),
            title,
            detail: None,
            status: PlanStepStatus::Pending,
        })
        .collect()
}

pub(super) fn map_plan_status(
    status: agent_client_protocol::v1::schema::PlanEntryStatus,
) -> PlanStepStatus {
    use agent_client_protocol::v1::schema::PlanEntryStatus;
    match status {
        PlanEntryStatus::Pending => PlanStepStatus::Pending,
        PlanEntryStatus::InProgress => PlanStepStatus::InProgress,
        PlanEntryStatus::Completed => PlanStepStatus::Done,
        // The schema is non-exhaustive; treat unknown variants as Pending.
        _ => PlanStepStatus::Pending,
    }
}

/// For the synthetic TodoWrite args payload. Matches what
/// `web/src/components/acp/ToolCards.tsx::normaliseTodoStatus` accepts.
pub(super) fn plan_status_to_str(
    status: &agent_client_protocol::v1::schema::PlanEntryStatus,
) -> &'static str {
    use agent_client_protocol::v1::schema::PlanEntryStatus;
    match status {
        PlanEntryStatus::Pending => "pending",
        PlanEntryStatus::InProgress => "in_progress",
        PlanEntryStatus::Completed => "completed",
        _ => "pending",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_plan_prefers_the_request_meta_over_raw_input() {
        let profile = crate::acp::agent_profiles::resolve("claude");
        let raw = serde_json::json!({"plan": "- raw"});
        let meta = serde_json::json!({"aoe": {"v": 4, "key": "k",
            "plan_proposal": {"markdown": "- meta"}}})
        .as_object()
        .cloned();
        let text = |meta| approval_plan_text(profile, Some(&raw), meta);
        assert_eq!(text(&meta).as_deref(), Some("- meta"));
        assert_eq!(text(&None).as_deref(), Some("- raw"));
    }
}
