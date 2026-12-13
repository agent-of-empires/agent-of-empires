//! The approval broker for a pane runtime.
//!
//! A pane agent answers through its plugin, not the control socket: the plugin's
//! snapshot carries the pending prompt and the wake keys, and
//! `plugin::agent_integration` writes the reply file and sends those keys into the
//! pane. The Daemon therefore publishes that prompt with a nonce of its own, and
//! answers `POST /api/sessions/{id}/acp/approvals/{nonce}` here, so a Client no
//! longer has to be the one that reads the snapshot and writes the pane.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aoe_plugin_api::agent_integration::{
    AgentIntegrationPrompt, AgentIntegrationResponse, IntegrationApprovalChoice,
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
    /// The prompt is still pending but took no such answer, including one it
    /// already took.
    Refused(String),
}

/// The one decision accepted for a pane prompt.
///
/// A plugin reads its reply file rather than answering a request, so two Clients
/// that answer the same nonce would each replace that file and both be told they
/// succeeded. The Daemon holds the accepted decision until the report names
/// another prompt, which refuses the second answer and keeps the approval off the
/// Session row in the meantime.
#[derive(Clone, Default)]
pub(crate) struct PaneApprovals {
    settled: Arc<Mutex<HashMap<String, Settled>>>,
    /// Held while one answer is published, so two Clients cannot both find the prompt
    /// unsettled and then each write its reply. Separate from `settled`, which the
    /// projection reads while an answer is publishing.
    answering: Arc<Mutex<()>>,
}

struct Settled {
    nonce: String,
    choice: IntegrationApprovalChoice,
}

impl PaneApprovals {
    /// Take the answer lane. Hold it across the settled check, the reply write and the
    /// record, then release it before waking the pane.
    fn answering(&self) -> std::sync::MutexGuard<'_, ()> {
        self.answering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The decision already accepted under `nonce`. The nonce is the prompt's
    /// identity, so a later prompt never matches an earlier answer.
    fn settled(&self, session: &str, nonce: &str) -> Option<IntegrationApprovalChoice> {
        let settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settled
            .get(session)
            .filter(|settled| settled.nonce == nonce)
            .map(|settled| settled.choice)
    }

    /// Record the decision an answer published. The reply file is written before
    /// the pane is woken, so recording here is what preserves the decision when
    /// the wake fails.
    fn record(&self, session: &str, nonce: &str, choice: IntegrationApprovalChoice) {
        let mut settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settled.insert(
            session.to_string(),
            Settled {
                nonce: nonce.to_string(),
                choice,
            },
        );
    }
}

fn choice_label(choice: IntegrationApprovalChoice) -> &'static str {
    match choice {
        IntegrationApprovalChoice::Allow => "allow",
        IntegrationApprovalChoice::AllowAlways => "allow always",
        IntegrationApprovalChoice::Deny => "deny",
    }
}

/// The pending approval a pane Session publishes, or none.
///
/// Only an `Approval` is published: a `Question` carries several selections and
/// free text, which has its own wire shape, so a Client answers it in the pane. A
/// prompt that was answered is published no more while the report still names it.
pub(crate) fn published(instance: &Instance, approvals: &PaneApprovals) -> Option<PendingApproval> {
    // `respond` refuses an answer once the configuration launches its own command
    // under the plugin's tool name, so publishing the prompt then would advertise
    // an approval nothing can answer.
    if !agent_integration::replies_configured(instance) {
        return None;
    }
    let snapshot = agent_integration::snapshot(instance)?;
    let prompt = snapshot.prompt.clone()?;
    let AgentIntegrationPrompt::Approval { title, .. } = &prompt else {
        return None;
    };
    let nonce = agent_integration::prompt_nonce(&snapshot, &prompt);
    if approvals.settled(&instance.id, &nonce).is_some() {
        return None;
    }
    Some(PendingApproval {
        nonce,
        tool_name: title.clone(),
        target: String::new(),
        destructive: false,
        // The plugin's keys are allow and deny, not a list of answers to render.
        choice: false,
    })
}

/// Answer the pane prompt published under `nonce`.
pub(crate) fn resolve(
    instance: &Instance,
    approvals: &PaneApprovals,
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
    // One answer at a time: two Clients must not both find this prompt unsettled and
    // then each write its reply.
    let answering = approvals.answering();
    if let Some(answered) = approvals.settled(&instance.id, nonce) {
        return PaneAnswer::Refused(format!(
            "this approval was already answered {}",
            choice_label(answered)
        ));
    }
    // The reply file is what settles the prompt, so the decision is recorded before
    // the pane is woken: a wake that fails must not leave the next Client free to
    // replace the answer the provider is about to read.
    if let Err(error) = agent_integration::publish_reply(
        instance,
        &snapshot,
        AgentIntegrationResponse::Approval { choice },
    ) {
        return PaneAnswer::Refused(error.to_string());
    }
    approvals.record(&instance.id, nonce, choice);
    drop(answering);
    if let Err(error) = agent_integration::wake_pane(instance, &snapshot.reply_keys) {
        tracing::warn!(
            target: "http.api.acp",
            session = %instance.id,
            %error,
            "pane approval reply written but the pane was not woken"
        );
    }
    PaneAnswer::Answered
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
                &PaneApprovals::default(),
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
                &PaneApprovals::default(),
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
                &PaneApprovals::default(),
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
                &PaneApprovals::default(),
                "pane-0123456789abcdef0123456789abcdef",
                ApprovalDecisionWire::Allow,
                None,
            ),
            PaneAnswer::Unverifiable(_)
        ));
    }

    #[test]
    fn an_accepted_decision_names_one_session_and_one_prompt() {
        let approvals = PaneApprovals::default();
        approvals.record("s-1", "pane-aaa", IntegrationApprovalChoice::Deny);
        assert_eq!(
            approvals.settled("s-1", "pane-aaa"),
            Some(IntegrationApprovalChoice::Deny)
        );
        assert_eq!(
            approvals.settled("s-1", "pane-bbb"),
            None,
            "a later prompt is not settled by an earlier answer"
        );
        assert_eq!(
            approvals.settled("s-2", "pane-aaa"),
            None,
            "one Session's answer is not another's"
        );
    }
}
