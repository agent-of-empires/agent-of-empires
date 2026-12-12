//! The approval broker for a pane runtime.
//!
//! A pane agent answers through its plugin, not the control socket: the plugin's
//! snapshot carries the pending prompt and the wake keys, and
//! `plugin::agent_integration::respond` writes the reply file and sends those
//! keys into the pane. The Daemon therefore publishes that prompt with a nonce of
//! its own, and answers `POST /api/sessions/{id}/acp/approvals/{nonce}` here, so a
//! Client no longer has to be the one that reads the snapshot and writes the pane.

use aoe_plugin_api::agent_integration::{
    AgentIntegrationPrompt, AgentIntegrationResponse, AgentIntegrationSnapshot,
    IntegrationApprovalChoice,
};

use crate::acp::protocol::ApprovalDecisionWire;
use crate::daemon::PendingApproval;
use crate::plugin::agent_integration::{self, PANE_NONCE_PREFIX};
use crate::session::Instance;

/// What the Daemon did with an answer posted to the approval endpoint.
pub(crate) enum PaneAnswer {
    /// Not a pane nonce, so the worker broker answers it.
    NotPane,
    Answered,
    /// Nothing is pending under that nonce any more.
    Gone(&'static str),
    /// The plugin's report could not be read or trusted, so the answer was not
    /// written. This is not evidence that the prompt was settled elsewhere.
    Unverifiable(&'static str),
    /// The prompt is still pending, so the Client can correct and resubmit.
    Refused(String),
}

/// The pending approval a pane Session publishes, or none.
///
/// Only an `Approval` is published: a `Question` carries several selections and
/// free text, which has its own wire shape, so a Client answers it in the pane.
pub(crate) fn pending(instance: &Instance) -> Vec<PendingApproval> {
    // `respond` refuses an answer once the configuration launches its own command
    // under the plugin's tool name, so publishing the prompt then would advertise
    // an approval nothing can answer.
    if !agent_integration::replies_configured(instance) {
        return Vec::new();
    }
    let Some((snapshot, prompt)) = pending_prompt(instance) else {
        return Vec::new();
    };
    let AgentIntegrationPrompt::Approval { title, .. } = &prompt else {
        return Vec::new();
    };
    vec![PendingApproval {
        nonce: agent_integration::prompt_nonce(&snapshot, &prompt),
        tool_name: title.clone(),
        target: String::new(),
        destructive: false,
        // The plugin's keys are allow and deny, not a list of answers to render.
        choice: false,
    }]
}

fn pending_prompt(
    instance: &Instance,
) -> Option<(AgentIntegrationSnapshot, AgentIntegrationPrompt)> {
    let snapshot = agent_integration::snapshot(instance)?;
    let prompt = snapshot.prompt.clone()?;
    Some((snapshot, prompt))
}

/// Answer the pane prompt published under `nonce`.
pub(crate) fn resolve(
    instance: &Instance,
    nonce: &str,
    decision: ApprovalDecisionWire,
    option_id: Option<String>,
) -> PaneAnswer {
    if !nonce.starts_with(PANE_NONCE_PREFIX) {
        return PaneAnswer::NotPane;
    }
    let choice = match decision {
        ApprovalDecisionWire::Allow => IntegrationApprovalChoice::Allow,
        ApprovalDecisionWire::AllowAlways => IntegrationApprovalChoice::AllowAlways,
        ApprovalDecisionWire::Deny => IntegrationApprovalChoice::Deny,
        // A dismissal is not an answer the plugin can read, and the prompt stays
        // pending in the pane, so say that rather than resolving it by a no-op.
        ApprovalDecisionWire::Cancelled => {
            return PaneAnswer::Refused(
                "a pane prompt cannot be dismissed; answer it allow or deny".to_string(),
            )
        }
    };
    if option_id.is_some() {
        return PaneAnswer::Refused("a pane prompt offers no option list".to_string());
    }
    // A settled prompt leaves a readable report whose `prompt` is gone, so an
    // unreadable report says nothing about settlement: it stays answerable.
    let Some(snapshot) = agent_integration::snapshot(instance) else {
        return PaneAnswer::Unverifiable(
            "the plugin's report is unavailable, so this answer was not written",
        );
    };
    let Some(prompt) = snapshot.prompt.clone() else {
        return PaneAnswer::Gone("that session has no pending plugin prompt");
    };
    if !matches!(prompt, AgentIntegrationPrompt::Approval { .. }) {
        return PaneAnswer::Gone("that session has no pending plugin approval");
    }
    if agent_integration::prompt_nonce(&snapshot, &prompt) != nonce {
        return PaneAnswer::Gone("that approval is no longer pending");
    }
    match agent_integration::respond(
        instance,
        &snapshot,
        AgentIntegrationResponse::Approval { choice },
    ) {
        Ok(()) => PaneAnswer::Answered,
        Err(error) => PaneAnswer::Refused(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(tool: &str) -> Instance {
        let mut instance = Instance::new("pane-approval-test", "/tmp");
        instance.tool = tool.to_string();
        instance.status = crate::session::Status::Running;
        instance
    }

    #[test]
    fn a_worker_nonce_is_left_to_the_worker_broker() {
        assert!(matches!(
            resolve(
                &instance("claude"),
                "0f6a1c9e-1e1c-4d2b-9a4c-2f0d3f9a7b1e",
                ApprovalDecisionWire::Allow,
                None,
            ),
            PaneAnswer::NotPane
        ));
    }

    #[test]
    fn a_pane_prompt_cannot_be_dismissed() {
        assert!(matches!(
            resolve(
                &instance("claude"),
                "pane-0123456789abcdef0123456789abcdef",
                ApprovalDecisionWire::Cancelled,
                None,
            ),
            PaneAnswer::Refused(_)
        ));
    }

    #[test]
    fn a_pane_prompt_offers_no_option_list() {
        assert!(matches!(
            resolve(
                &instance("claude"),
                "pane-0123456789abcdef0123456789abcdef",
                ApprovalDecisionWire::Allow,
                Some("opt-1".to_string()),
            ),
            PaneAnswer::Refused(_)
        ));
    }

    #[test]
    fn a_pane_nonce_without_a_verifiable_report_is_not_read_as_settled() {
        assert!(matches!(
            resolve(
                &instance("claude"),
                "pane-0123456789abcdef0123456789abcdef",
                ApprovalDecisionWire::Allow,
                None,
            ),
            PaneAnswer::Unverifiable(_)
        ));
    }
}
