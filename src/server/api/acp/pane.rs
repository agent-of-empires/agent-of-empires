//! The approval broker for a pane runtime.
//!
//! A pane agent answers through its plugin, not the control socket: the plugin's
//! snapshot carries the pending prompt and the wake keys, and
//! `plugin::agent_integration` writes the reply file and sends those keys into the
//! pane. The Daemon therefore publishes that prompt with a nonce of its own, and
//! answers `POST /api/sessions/{id}/acp/approvals/{nonce}` here, so a Client no
//! longer has to be the one that reads the snapshot and writes the pane.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aoe_plugin_api::agent_integration::{
    AgentIntegrationPrompt, AgentIntegrationResponse, IntegrationApprovalChoice,
};

use crate::acp::protocol::ApprovalDecisionWire;
use crate::daemon::PendingApproval;
use crate::plugin::agent_integration::{self, PANE_NONCE_PREFIX};
use crate::server::api::sessions::lock_sessions_for_write;
use crate::server::mcp::reach::reach_for;
use crate::server::AppState;
use crate::session::{Instance, StartBlocked};

/// What the Daemon did with an answer posted to the approval endpoint.
pub(crate) enum PaneAnswer {
    /// Not a pane nonce, so the worker broker answers it.
    NotPane,
    /// The reply was published and the pane woken. Delivery is confirmed when the
    /// plugin's report stops naming the prompt.
    Answered,
    /// Nothing is pending under that nonce any more.
    Gone(&'static str),
    /// The plugin's report could not be read or trusted, so the answer was not
    /// written. This is not evidence that the prompt was settled elsewhere.
    Unverifiable(&'static str),
    /// The prompt is still pending but took no such answer, including a
    /// different answer to one it already took.
    Refused(String),
    /// The decision was recorded but its delivery failed, so the provider may still
    /// be waiting. Repeating the same decision publishes a fresh reply and wakes the
    /// pane again.
    WakeFailed(String),
}

/// The one decision accepted for a pane prompt.
///
/// A plugin reads its reply file rather than answering a request, so two Clients
/// that answer the same nonce would each replace that file and both be told they
/// succeeded. The Daemon holds the accepted decision while the report still names
/// the prompt, which refuses a different answer and keeps the prompt published with
/// that decision so only the same choice can be retried.
#[derive(Clone, Default)]
pub(crate) struct PaneApprovals {
    settled: Arc<Mutex<HashMap<String, Settled>>>,
    /// One lane per Session, held from before the snapshot read through the wake so
    /// two Clients cannot both find the prompt unsettled and then each write its reply.
    /// Separate from `settled`, which the projection reads while an answer is publishing.
    answering: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Where the accepted decisions outlive the process, so a Daemon restart while the
    /// provider still awaits the reply cannot let the other answer replace it.
    store: Option<Arc<PathBuf>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Settled {
    nonce: String,
    choice: IntegrationApprovalChoice,
    /// When the answer was accepted, so the file keeps its newest entries.
    #[serde(default)]
    at_ms: u64,
}

/// Most accepted decisions the file keeps; one per Session, so this only bounds
/// Sessions that no longer exist.
const MAX_SETTLED: usize = 256;

impl PaneApprovals {
    /// A broker whose accepted decisions are also kept at `path`, and read back from it so
    /// a restart while a provider still awaits its reply keeps that reply.
    pub(crate) fn with_store(path: PathBuf) -> Self {
        let settled = load_settled(&path);
        Self {
            settled: Arc::new(Mutex::new(settled)),
            answering: Arc::default(),
            store: Some(Arc::new(path)),
        }
    }

    /// Take this Session's answer lane. Hold it across the snapshot read, the settled
    /// check, the reply write and the wake, so one Session's stuck tmux call does not
    /// block another Session's approvals.
    fn answering(&self, session: &str) -> Arc<Mutex<()>> {
        let mut lanes = self
            .answering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(lanes.entry(session.to_string()).or_default())
    }

    /// The accepted decision under `nonce`, if this broker holds it. The nonce is the
    /// prompt's identity, so a later prompt never matches an earlier answer.
    fn entry(&self, session: &str, nonce: &str) -> Option<Settled> {
        let settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settled
            .get(session)
            .filter(|settled| settled.nonce == nonce)
            .cloned()
    }

    #[cfg(test)]
    fn settled(&self, session: &str, nonce: &str) -> Option<IntegrationApprovalChoice> {
        self.entry(session, nonce).map(|entry| entry.choice)
    }

    /// Record the decision an answer published. The reply file is written before
    /// the pane is woken, so recording here is what preserves the decision when
    /// delivery fails.
    pub(crate) fn record(&self, session: &str, nonce: &str, choice: IntegrationApprovalChoice) {
        let at_ms = u64::try_from(crate::time::Timestamp::now().as_millis()).unwrap_or(0);
        let mut settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settled.insert(
            session.to_string(),
            Settled {
                nonce: nonce.to_string(),
                choice,
                at_ms,
            },
        );
        trim_settled(&mut settled);
        self.save(&settled);
    }

    /// Recover the decision a durable reply file carries when the record written with
    /// it was lost. The reply is already durable, so only memory needs the entry. If
    /// the Session already holds another prompt's settled decision, the newer prompt
    /// wins and nothing is recovered.
    fn recover(
        &self,
        session: &str,
        nonce: &str,
        choice: IntegrationApprovalChoice,
    ) -> Option<Settled> {
        let at_ms = u64::try_from(crate::time::Timestamp::now().as_millis()).unwrap_or(0);
        let mut settled = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = settled.get(session) {
            return (existing.nonce == nonce).then(|| existing.clone());
        }
        let entry = Settled {
            nonce: nonce.to_string(),
            choice,
            at_ms,
        };
        settled.insert(session.to_string(), entry.clone());
        trim_settled(&mut settled);
        Some(entry)
    }

    fn save(&self, settled: &HashMap<String, Settled>) {
        let Some(path) = &self.store else {
            return;
        };
        // Best effort: the reply file already carries the decision, and a restart
        // recovers from it when this record is lost.
        if let Err(error) = save_settled(path, settled) {
            tracing::warn!(
                target: "http.api.acp",
                path = %path.display(),
                %error,
                "could not persist an accepted pane approval"
            );
        }
    }
}

/// The accepted decisions a previous Daemon kept, newest first when over the cap.
fn load_settled(path: &Path) -> HashMap<String, Settled> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(mut settled) = serde_json::from_str::<HashMap<String, Settled>>(&raw) else {
        tracing::warn!(
            target: "http.api.acp",
            path = %path.display(),
            "ignoring an unreadable pane approval record"
        );
        return HashMap::new();
    };
    trim_settled(&mut settled);
    settled
}

/// Keep the newest `MAX_SETTLED` decisions, both on load and after each insert.
fn trim_settled(settled: &mut HashMap<String, Settled>) {
    if settled.len() <= MAX_SETTLED {
        return;
    }
    let mut newest: Vec<(String, u64)> = settled
        .iter()
        .map(|(session, entry)| (session.clone(), entry.at_ms))
        .collect();
    newest.sort_by_key(|(_, at_ms)| std::cmp::Reverse(*at_ms));
    for (session, _) in newest.into_iter().skip(MAX_SETTLED) {
        settled.remove(&session);
    }
}

fn save_settled(path: &Path, settled: &HashMap<String, Settled>) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec(settled)?;
    crate::session::atomic_write(path, &json)
}

fn decision_value(choice: IntegrationApprovalChoice) -> &'static str {
    match choice {
        IntegrationApprovalChoice::Allow => "Allow",
        IntegrationApprovalChoice::AllowAlways => "AllowAlways",
        IntegrationApprovalChoice::Deny => "Deny",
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
/// prompt that was answered stays published with its accepted choice while the
/// report still names it, so that choice remains retryable until the provider
/// moves past the prompt.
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
    let settled = match approvals.entry(&instance.id, &nonce) {
        Some(settled) => Some(settled),
        // The reply is durable, so publish its decision even when another prompt's
        // record occupies the session entry. With no reply, publish it unanswered.
        None => {
            agent_integration::published_reply_choice(instance, &snapshot, &prompt).map(|choice| {
                approvals
                    .recover(&instance.id, &nonce, choice)
                    .unwrap_or(Settled {
                        nonce: nonce.clone(),
                        choice,
                        at_ms: 0,
                    })
            })
        }
    };
    let (accepted_decision, retry) = match settled {
        Some(settled) => (Some(decision_value(settled.choice).to_string()), true),
        None => (None, false),
    };
    Some(PendingApproval {
        nonce,
        tool_name: title.clone(),
        target: String::new(),
        destructive: false,
        // The plugin's keys are allow and deny, not a list of answers to render.
        choice: false,
        accepted_decision,
        retry,
    })
}

fn manager_chain<'a>(instances: &'a [Instance], id: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::successors(Some(id), move |id| {
        instances
            .iter()
            .find(|instance| instance.id == *id)
            .and_then(|instance| instance.parent_session_id.as_deref())
    })
    .take(instances.len() + 1)
}

/// Why an answer never reached the broker.
pub(crate) enum PaneDispatchError {
    /// The scoped caller lost its authority over the Session while the answer waited.
    OutOfScope,
    Blocked(StartBlocked),
    Task(tokio::task::JoinError),
}

/// [`resolve`] for the Session `id` the Daemon serves, `NotPane` when it is structured or gone.
///
/// The nonce's prefix decides which broker owns the answer. Only the pane route takes the
/// Session's instance lock, held across the answer so a restart cannot swap the launch
/// mid-delivery. A worker approval must not wait behind a same-Session adapter install,
/// which holds that lock for up to 180 s while the native request's deadline is 15 s.
///
/// A scoped caller's manager paths stay locked through publication. If a changed path needs
/// another lock, refuse rather than acquire it out of order.
pub(crate) async fn answer(
    state: &Arc<AppState>,
    id: &str,
    nonce: &str,
    decision: ApprovalDecisionWire,
    option_id: Option<String>,
    scoped_caller: Option<&str>,
) -> Result<PaneAnswer, PaneDispatchError> {
    if !nonce.starts_with(PANE_NONCE_PREFIX) {
        return Ok(PaneAnswer::NotPane);
    }
    let guards = match scoped_caller {
        Some(caller) => {
            let ids = {
                let instances = state.instances.read().await;
                let mut ids: Vec<String> = Vec::new();
                for manager in
                    manager_chain(&instances, caller).chain(manager_chain(&instances, id))
                {
                    if !ids.iter().any(|id| id == manager) {
                        ids.push(manager.to_owned());
                    }
                }
                ids
            };
            let refs: Vec<_> = ids.iter().map(String::as_str).collect();
            let held = lock_sessions_for_write(state, &refs).await;
            let reach = reach_for(&state.instances, caller).await;
            let allowed = {
                let instances = state.instances.read().await;
                manager_chain(&instances, caller)
                    .chain(manager_chain(&instances, id))
                    .all(|manager| ids.iter().any(|id| id == manager))
                    && reach.administers(&instances, id)
            };
            if !allowed {
                return Err(PaneDispatchError::OutOfScope);
            }
            (Some(held), None)
        }
        None => (None, Some(state.instance_lock(id).await.lock_owned().await)),
    };
    let Some(instance) = crate::server::api::find_instance(state, id)
        .await
        .filter(|instance| !instance.is_structured())
    else {
        return Ok(PaneAnswer::NotPane);
    };
    instance
        .ensure_startable()
        .map_err(PaneDispatchError::Blocked)?;
    let approvals = state.pane_approvals.clone();
    let nonce = nonce.to_string();
    let answer = tokio::task::spawn_blocking(move || {
        let _guards = guards;
        resolve(&instance, &approvals, &nonce, decision, option_id)
    })
    .await
    .map_err(PaneDispatchError::Task)?;
    // Either way the decision is accepted, so the row now carries it and its retry state.
    if matches!(answer, PaneAnswer::Answered | PaneAnswer::WakeFailed(_)) {
        state.runtime.bump_projection();
    }
    Ok(match answer {
        PaneAnswer::WakeFailed(error) => PaneAnswer::WakeFailed(format!(
            "the decision is recorded but the pane was not woken: {error}"
        )),
        answer => answer,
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
    // Take the Session's lane before reading the report, so a retry that waited
    // cannot wake a prompt that moved on or a pane that was replaced.
    let lane = approvals.answering(&instance.id);
    let answering = lane
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let settled = match approvals.entry(&instance.id, nonce) {
        Some(settled) => Some(settled),
        None => agent_integration::published_reply_choice(instance, &snapshot, &prompt).map(
            |accepted| {
                approvals
                    .recover(&instance.id, nonce, accepted)
                    .unwrap_or(Settled {
                        nonce: nonce.to_string(),
                        choice: accepted,
                        at_ms: 0,
                    })
            },
        ),
    };
    if let Some(settled) = settled {
        if settled.choice != choice {
            return PaneAnswer::Refused(format!(
                "this approval was already answered {}",
                choice_label(settled.choice)
            ));
        }
        // The same decision again: the report still names the prompt, so delivery is
        // not acknowledged. Publish a fresh reply, with a new response id, so a
        // provider that rejected the earlier delivery can accept this retry, then
        // wake the pane again. Hold the answer lock so two retries cannot both send
        // keys for the same attempt.
        if !agent_integration::replies_configured(instance) {
            return PaneAnswer::Refused(
                "the provider integration no longer owns this reply".to_string(),
            );
        }
        if let Err(error) = agent_integration::publish_reply(
            instance,
            &snapshot,
            AgentIntegrationResponse::Approval { choice },
        ) {
            return PaneAnswer::WakeFailed(error.to_string());
        }
        return match agent_integration::wake_pane(instance, &snapshot.reply_keys) {
            Ok(()) => PaneAnswer::Answered,
            Err(error) => PaneAnswer::WakeFailed(error.to_string()),
        };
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
    if let Err(error) = agent_integration::wake_pane(instance, &snapshot.reply_keys) {
        // The decision stands and the reply file holds it, so say the wake failed rather
        // than answered: a Client that shows the prompt answered would hide a provider
        // that is still waiting, and only this answer may be retried.
        return PaneAnswer::WakeFailed(error.to_string());
    }
    drop(answering);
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

    /// A Daemon restart while the provider still awaits its reply: the revived broker
    /// derives the same nonce from the same report, so without the record it would take the
    /// opposite answer and overwrite the reply the provider is about to read.
    #[test]
    fn an_accepted_decision_survives_a_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pane_approvals.json");
        let first = PaneApprovals::with_store(path.clone());
        first.record("s-1", "pane-aaa", IntegrationApprovalChoice::Deny);

        let revived = PaneApprovals::with_store(path);
        assert_eq!(
            revived.settled("s-1", "pane-aaa"),
            Some(IntegrationApprovalChoice::Deny),
            "the revived broker knows the prompt is already answered"
        );
        assert_eq!(revived.settled("s-1", "pane-bbb"), None);
    }

    #[test]
    fn an_unreadable_record_costs_only_the_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pane_approvals.json");
        std::fs::write(&path, b"not json").unwrap();
        let approvals = PaneApprovals::with_store(path);
        assert_eq!(approvals.settled("s-1", "pane-aaa"), None);
    }

    #[test]
    fn the_record_keeps_its_newest_decisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pane_approvals.json");
        let approvals = PaneApprovals::with_store(path.clone());
        for index in 0..MAX_SETTLED + 8 {
            approvals.record(
                &format!("s-{index}"),
                &format!("pane-{index:032}"),
                IntegrationApprovalChoice::Allow,
            );
        }
        let revived = PaneApprovals::with_store(path);
        let kept = revived
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(
            kept, MAX_SETTLED,
            "the file keeps a bounded number of answers"
        );
    }

    #[test]
    fn recovering_an_older_reply_never_replaces_a_newer_prompt() {
        let approvals = PaneApprovals::default();
        approvals.record("s-1", "pane-bbb", IntegrationApprovalChoice::Allow);
        assert!(
            approvals
                .recover("s-1", "pane-aaa", IntegrationApprovalChoice::Deny)
                .is_none(),
            "the older reply must not overwrite the newer prompt"
        );
        assert_eq!(
            approvals.settled("s-1", "pane-bbb"),
            Some(IntegrationApprovalChoice::Allow)
        );
        assert_eq!(approvals.settled("s-1", "pane-aaa"), None);
        assert!(
            approvals
                .recover("s-1", "pane-bbb", IntegrationApprovalChoice::Allow)
                .is_some(),
            "the same prompt's recovery is returned"
        );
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
