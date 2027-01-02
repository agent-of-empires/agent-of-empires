//! `session/request_permission` and elicitation requests, which aoe answers
//! from the approval policy or by asking the user.

use crate::acp::agent_profiles;
use crate::acp::aoe_meta::{Handled, Primitive};
use crate::acp::approvals::{
    is_choice_list, ApprovalDecision, ApprovalOption, ApprovalOptionKind, Nonce,
};
use crate::acp::elicitations::{parse_elicitation, ElicitationOutcome, ElicitationRequest};
use crate::acp::event_sender::EventSender;
use crate::acp::permissions::build_approval_for_input;
use crate::acp::state::{Event, ToolCall};
use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, ElicitationAction, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
};
use std::sync::Arc;

#[cfg(test)]
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{trace, warn};

use super::fs_handlers::enter_timestamp_ns;
use super::pending::{
    ApprovalResolutionMessage, ElicitationResolutionMessage, PendingResolver, PendingResponder,
    PendingResponders,
};
use super::plan::approval_plan_text;
use super::tool_context::{permission_raw_input_with_context, ToolContextCache};
use super::tool_output::{clean_tool_name, full_prompt, preview_optional_args, tool_kind_str};

/// A kind we cannot map back is dropped rather than guessed at, so no client
/// offers a button whose meaning is unknown. Previews come from the envelopes on
/// the request and on each option.
pub(super) fn approval_options(
    options: &[agent_client_protocol::v1::schema::PermissionOption],
    request_meta: &Option<agent_client_protocol::v1::schema::Meta>,
) -> Vec<ApprovalOption> {
    let previews = crate::acp::aoe_meta::option_previews(
        std::iter::once(request_meta).chain(options.iter().map(|o| &o.meta)),
    );
    options
        .iter()
        .filter_map(|o| {
            let kind = match o.kind {
                PermissionOptionKind::AllowOnce => ApprovalOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways => ApprovalOptionKind::AllowAlways,
                PermissionOptionKind::RejectOnce => ApprovalOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways => ApprovalOptionKind::RejectAlways,
                _ => return None,
            };
            Some(ApprovalOption {
                option_id: o.option_id.0.to_string(),
                name: o.name.clone(),
                kind,
                preview: crate::acp::aoe_meta::preview_for(&previews, &o.option_id.0),
            })
        })
        .collect()
}

/// `requested` is an `option_id` the client picked off the agent's own labels
/// and is authoritative: an id matching nothing is a stale card, and answering
/// by kind would send an option the user never picked, so it resolves to
/// `None` and the caller cancels. Without one, the decision picks by kind.
pub(super) fn pick_option_id(
    options: &[agent_client_protocol::v1::schema::PermissionOption],
    decision: ApprovalDecision,
    requested: Option<&str>,
) -> Option<agent_client_protocol::v1::schema::PermissionOptionId> {
    if let Some(requested) = requested {
        return options
            .iter()
            .find(|o| o.option_id.0.as_ref() == requested)
            .map(|o| o.option_id.clone());
    }
    let preferred_kinds = match decision {
        ApprovalDecision::Allow => &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ][..],
        ApprovalDecision::AllowAlways => &[
            PermissionOptionKind::AllowAlways,
            PermissionOptionKind::AllowOnce,
        ][..],
        ApprovalDecision::Deny => &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ][..],
        // Synthetic, from the daemon-restart rehydration sweep: the agent
        // never sees it, so the caller falls through to `Cancelled`.
        ApprovalDecision::Cancelled => &[][..],
    };
    for kind in preferred_kinds {
        if let Some(opt) = options.iter().find(|o| &o.kind == kind) {
            return Some(opt.option_id.clone());
        }
    }
    None
}

/// What an option actually stands for. A card answering by `option_id` sends
/// an allow-shaped decision alongside it, so without this a reject-kind option
/// would broadcast as an allow and leave the tool card running. `None` for a
/// kind newer than this build, which keeps the client's decision.
fn decision_for_option(
    options: &[agent_client_protocol::v1::schema::PermissionOption],
    option_id: &agent_client_protocol::v1::schema::PermissionOptionId,
) -> Option<ApprovalDecision> {
    let kind = options.iter().find(|o| &o.option_id == option_id)?.kind;
    match kind {
        PermissionOptionKind::AllowOnce => Some(ApprovalDecision::Allow),
        PermissionOptionKind::AllowAlways => Some(ApprovalDecision::AllowAlways),
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
            Some(ApprovalDecision::Deny)
        }
        _ => None,
    }
}

/// Pairs the start frame `handle_permission_request` emits; without it a
/// denied tool hangs on "running" until the turn ends (#1713). This bypasses
/// the context cache, so the call is forgotten here.
async fn emit_permission_denied(
    event_tx: &EventSender,
    tool_context_cache: Option<&ToolContextCache>,
    tool_call_id: &str,
    content: &str,
) {
    if let Some(cache) = tool_context_cache {
        cache
            .lock()
            .expect("tool context cache mutex poisoned")
            .remove(tool_call_id);
    }
    _ = event_tx
        .historical()
        .send(Event::ToolCallCompleted {
            tool_call_id: tool_call_id.to_string(),
            is_error: true,
            content: content.to_string(),
            output: Vec::new(),
            completed_at: crate::time::Timestamp::now(),
            async_subagent: false,
            output_redacted: false,
        })
        .await;
}

/// Clear the approval card and close the start frame `handle_permission_request`
/// emitted. Neither a cancel nor an unmatched option produces an agent
/// completion, so nothing else would terminate the tool card (#1713).
async fn cancel_approval(
    event_tx: &EventSender,
    tool_context_cache: Option<&ToolContextCache>,
    nonce: &Nonce,
    tool_call_id: &str,
) {
    _ = event_tx
        .send(Event::ApprovalResolved {
            nonce: nonce.clone(),
            decision: ApprovalDecision::Cancelled,
        })
        .await;
    emit_permission_denied(
        event_tx,
        tool_context_cache,
        tool_call_id,
        "permission cancelled",
    )
    .await;
}

#[allow(
    clippy::too_many_arguments,
    reason = "Permission dispatch combines request and tool context with a caller-held admission guard"
)]
pub(super) async fn handle_permission_request(
    request: RequestPermissionRequest,
    event_tx: EventSender,
    pending: PendingResponders,
    profile: &'static agent_profiles::AgentProfile,
    handled: Handled,
    proxied: bool,
    presentations: &agent_profiles::ToolPresentations,
    tool_context_cache: Option<ToolContextCache>,
    native_callback: Option<Arc<super::session_identity::CapturedCallback>>,
) -> Result<RequestPermissionResponse, agent_client_protocol::Error> {
    let enter_ns = enter_timestamp_ns();
    let tool_call_id = request.tool_call.tool_call_id.0.to_string();
    trace!(
        target: "acp.protocol.tool_dispatch",
        handler = "permission_request",
        tool_call_id = %tool_call_id,
        enter_ns,
        "ACP request handler entered"
    );
    let title = request
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "tool call".into());
    let tool_name = clean_tool_name(request.tool_call.fields.name.as_deref());
    // Gemini can omit raw input, and opencode can reuse a call id.
    let (enriched_raw_input, already_started, cached_title, cached_name) = {
        let mut cache = tool_context_cache
            .as_ref()
            .map(|cache| cache.lock().expect("tool context cache mutex poisoned"));
        let input = permission_raw_input_with_context(
            request.tool_call.fields.raw_input.as_ref(),
            cache.as_ref().and_then(|cache| cache.get(&tool_call_id)),
        );
        if let Some(cache) = cache.as_mut() {
            cache.record_presentation_keys(
                presentations,
                &tool_call_id,
                request.tool_call.fields.title.as_deref(),
                tool_name.as_deref(),
            );
            if let Some(raw) = request.tool_call.fields.raw_input.as_ref() {
                cache.record_permission_input(&tool_call_id, raw);
            }
        }
        (
            input,
            proxied
                && cache
                    .as_ref()
                    .is_some_and(|cache| cache.is_started(&tool_call_id)),
            cache
                .as_ref()
                .filter(|_| request.tool_call.fields.title.is_none())
                .and_then(|c| c.presented_title(&tool_call_id)),
            cache
                .as_ref()
                .filter(|_| tool_name.is_none())
                .and_then(|c| c.presented_name(&tool_call_id)),
        )
    };
    let args_preview = preview_optional_args(enriched_raw_input.as_ref());
    let tool_presentation = agent_profiles::tool_presentation(
        presentations,
        cached_title.as_deref().unwrap_or(&title),
        tool_name.as_deref().or(cached_name.as_deref()),
        enriched_raw_input.as_ref(),
    );
    let tool_call = ToolCall {
        prompt: enriched_raw_input.as_ref().and_then(full_prompt),
        id: request.tool_call.tool_call_id.0.to_string(),
        name: title,
        kind: request
            .tool_call
            .fields
            .kind
            .as_ref()
            .map(tool_kind_str)
            .unwrap_or_else(|| "other".into()),
        args_preview,
        started_at: crate::time::Timestamp::now(),
        // A claimed parent belongs to the proxy's start frame; the reducer keeps it.
        parent_tool_call_id: (!handled.contains(Primitive::ParentToolCall))
            .then(|| profile.parent_tool_use_id_from_meta(&request.tool_call.meta))
            .flatten(),
        memory_recall: None,
        tool_name,
        tool_presentation,
        diffs: Vec::new(),
    };
    // Gemini may omit the start frame. A proxy start already on record only
    // needs the metadata this request adds.
    let start_event = if already_started {
        let title = request.tool_call.fields.title.clone();
        let args_preview = Some(tool_call.args_preview.clone()).filter(|a| !a.trim().is_empty());
        let parent_tool_call_id = tool_call.parent_tool_call_id.clone();
        let tool_name = tool_call.tool_name.clone();
        let tool_presentation = tool_call.tool_presentation.clone();
        (title.is_some()
            || args_preview.is_some()
            || parent_tool_call_id.is_some()
            || tool_name.is_some()
            || tool_presentation.is_some())
        .then(|| Event::ToolCallUpdated {
            tool_call_id: tool_call_id.clone(),
            title,
            args_preview,
            prompt: tool_call.prompt.clone(),
            started_at: None,
            diffs: None,
            parent_tool_call_id,
            tool_name,
            tool_presentation,
        })
    } else {
        Some(Event::ToolCallStarted {
            tool_call: tool_call.clone(),
        })
    };
    if let Some(event) = start_event {
        _ = event_tx.historical().send(event).await;
    }
    let offered = approval_options(&request.options, &request.meta);
    // A choice list (N same-kind options) must never be answered by kind: a
    // generic client rendered no labels and sent no option id, so by-kind
    // selection would answer the agent's first option for the user (#3741).
    let choice_list = is_choice_list(&offered);
    let mut approval = build_approval_for_input(tool_call, offered, enriched_raw_input.as_ref());
    // A destructive approval keeps the card's hold-to-allow, which the plan
    // modal's Allow would bypass.
    if !approval.destructive {
        approval.plan = approval_plan_text(profile, enriched_raw_input.as_ref(), &request.meta);
    }
    let nonce = approval.nonce.clone();

    let event = Event::ApprovalRequested { approval };
    let (publication, event) = match &native_callback {
        Some(callback) => (
            Some(Arc::new(super::pending::PendingRequestPublication::new(
                Arc::new(event),
                Arc::clone(callback),
                callback.connection.clone(),
                &pending,
            ))),
            None,
        ),
        None => (None, Some(event)),
    };
    let (resolve_tx, resolve_rx) = oneshot::channel::<ApprovalResolutionMessage>();
    let published = match event_tx.reserve().await {
        Ok(permit) => {
            let (mut responders, _decision) = match &publication {
                Some(publication) => {
                    let (responders, native, registry) = publication
                        .lock_responders_for_publication(&pending)
                        .await
                        .map_err(|_| super::session_identity::SessionIngress::request_refused())?;
                    (responders, Some((native, registry)))
                }
                None => (pending.lock().await, None),
            };
            responders.insert(
                nonce.clone(),
                PendingResponder {
                    resolver: PendingResolver::Approval(resolve_tx),
                    publication: publication.clone(),
                },
            );
            if let Some(publication) = &publication {
                permit.send_pending_request(Arc::clone(publication));
            } else {
                permit.send(event.expect("non-Native request retains its owned payload"));
            }
            true
        }
        Err(_) => false,
    };
    if !published {
        if publication.is_some() {
            return Err(agent_client_protocol::Error::internal_error()
                .data("native approval request could not be published"));
        }
        // Receiver gone: cancel.
        pending.lock().await.remove(&nonce);
        trace!(
            target: "acp.protocol.tool_dispatch",
            handler = "permission_request",
            tool_call_id = %tool_call_id,
            enter_ns,
            elapsed_ns = enter_timestamp_ns() - enter_ns,
            outcome = "receiver_gone",
            "ACP request handler exited"
        );
        return Ok(RequestPermissionResponse::new(
            RequestPermissionOutcome::Cancelled,
        ));
    }

    // The wait is on the human, so it must not stall the dispatch loop.
    // #1147: comparing this against the exit trace shows how long approval
    // blocked the agent's turn.
    let await_enter_ns = enter_timestamp_ns();
    trace!(
        target: "acp.protocol.tool_dispatch",
        handler = "permission_request",
        tool_call_id = %tool_call_id,
        enter_ns,
        await_offset_ns = await_enter_ns - enter_ns,
        "awaiting approval resolution"
    );
    // Build outcome + its label together so the exit event never re-matches on
    // a foreign `#[non_exhaustive]` enum it doesn't fully own.
    let (outcome, outcome_label): (RequestPermissionOutcome, &'static str) = match resolve_rx.await
    {
        Err(_)
            if publication
                .as_ref()
                .is_some_and(|publication| !publication.published_at(u64::MAX)) =>
        {
            return Err(agent_client_protocol::Error::internal_error()
                .data("native approval request could not be published"));
        }
        Ok(ApprovalResolutionMessage::Decision {
            decision,
            option_id: requested,
        }) => {
            // The generic allow/deny dialogs send no option id, so they cannot
            // answer a choice list; cancel so the user picks where the labels
            // are rendered.
            let choice_list_unanswered = requested.is_none() && choice_list;
            if let Some(option_id) =
                pick_option_id(&request.options, decision, requested.as_deref())
                    .filter(|_| !choice_list_unanswered)
            {
                // An option the client named outranks the decision it sent
                // with it: the option is what the user actually pressed.
                let decision = match requested {
                    Some(_) => {
                        decision_for_option(&request.options, &option_id).unwrap_or(decision)
                    }
                    None => decision,
                };
                _ = event_tx
                    .send(Event::ApprovalResolved {
                        nonce: nonce.clone(),
                        decision,
                    })
                    .await;
                // A denied tool never runs, so close its start frame (#1713).
                if matches!(decision, ApprovalDecision::Deny) {
                    emit_permission_denied(
                        &event_tx,
                        tool_context_cache.as_ref(),
                        &tool_call_id,
                        "permission denied",
                    )
                    .await;
                }
                (
                    RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id)),
                    "selected",
                )
            } else {
                warn!(
                    target: "acp.protocol",
                    choice_list = choice_list_unanswered,
                    "no option matched (decision {decision:?}, requested {requested:?}); cancelling"
                );
                cancel_approval(
                    &event_tx,
                    tool_context_cache.as_ref(),
                    &nonce,
                    &tool_call_id,
                )
                .await;
                (RequestPermissionOutcome::Cancelled, "cancelled")
            }
        }
        // An explicit cancel_permission, or the resolver dropped on teardown.
        Ok(ApprovalResolutionMessage::Cancelled) | Err(_) => {
            cancel_approval(
                &event_tx,
                tool_context_cache.as_ref(),
                &nonce,
                &tool_call_id,
            )
            .await;
            (RequestPermissionOutcome::Cancelled, "cancelled")
        }
    };
    let exit_ns = enter_timestamp_ns();
    trace!(
        target: "acp.protocol.tool_dispatch",
        handler = "permission_request",
        tool_call_id = %tool_call_id,
        enter_ns,
        elapsed_ns = exit_ns - enter_ns,
        await_ns = exit_ns - await_enter_ns,
        outcome = outcome_label,
        "responding to permission request"
    );
    if let Some(publication) = &publication {
        publication
            .wait_for_publication_guard()
            .await
            .map_err(|_| super::session_identity::SessionIngress::request_refused())?;
    }
    Ok(RequestPermissionResponse::new(outcome))
}

/// `elicitation/create`, surfaced because we advertise `elicitation.form` and
/// `elicitation.url`. Mirrors `handle_permission_request`. A cancel and an
/// unparseable form schema or unsafe URL both fall back to a graceful response so the agent's turn never hangs.
pub(super) async fn handle_elicitation_request(
    request: ElicitationRequest,
    event_tx: EventSender,
    pending: PendingResponders,
    native_callback: Option<Arc<super::session_identity::CapturedCallback>>,
) -> Result<CreateElicitationResponse, agent_client_protocol::Error> {
    let nonce = Nonce::new();
    let elicitation =
        match parse_elicitation(nonce.clone(), &request, crate::time::Timestamp::now()) {
            Ok(elicitation) => elicitation,
            Err(e) => {
                // Cancel, not Decline: the question was never shown, so "user
                // skipped" would misrepresent it.
                warn!(target: "acp.protocol", "unsupported elicitation, cancelling: {e}");
                _ = event_tx
                    .send(Event::SessionNotice {
                        severity: "warning".to_string(),
                        title: "The agent's request was cancelled".to_string(),
                        description: Some(format!("AoE could not show it: {e}.")),
                        key: None,
                    })
                    .await;
                return Ok(CreateElicitationResponse::new(ElicitationAction::Cancel));
            }
        };
    let event = Event::ElicitationRequested {
        elicitation: elicitation.clone(),
    };
    let (publication, event) = match &native_callback {
        Some(callback) => (
            Some(Arc::new(super::pending::PendingRequestPublication::new(
                Arc::new(event),
                Arc::clone(callback),
                callback.connection.clone(),
                &pending,
            ))),
            None,
        ),
        None => (None, Some(event)),
    };

    let (resolve_tx, resolve_rx) = oneshot::channel::<ElicitationResolutionMessage>();
    // Request purpose was frozen at native framing, before any queue or wait.
    let published = match event_tx.reserve().await {
        Ok(permit) => {
            let (mut responders, _decision) = match &publication {
                Some(publication) => {
                    let (responders, native, registry) = publication
                        .lock_responders_for_publication(&pending)
                        .await
                        .map_err(|_| super::session_identity::SessionIngress::request_refused())?;
                    (responders, Some((native, registry)))
                }
                None => (pending.lock().await, None),
            };
            responders.insert(
                nonce.clone(),
                PendingResponder {
                    resolver: PendingResolver::Elicitation {
                        elicitation: Box::new(elicitation.clone()),
                        resolver: resolve_tx,
                    },
                    publication: publication.clone(),
                },
            );
            if let Some(publication) = &publication {
                permit.send_pending_request(Arc::clone(publication));
            } else {
                permit.send(event.expect("non-Native request retains its owned payload"));
            }
            true
        }
        Err(_) => false,
    };
    if !published {
        if publication.is_some() {
            return Err(agent_client_protocol::Error::internal_error()
                .data("native elicitation request could not be published"));
        }
        return Ok(CreateElicitationResponse::new(ElicitationAction::Cancel));
    }

    // A journal failure is a host refusal, not a user cancellation.
    let ElicitationResolutionMessage {
        response,
        outcome,
        answers,
    } = match resolve_rx.await {
        Ok(resolution) => resolution,
        Err(_)
            if publication
                .as_ref()
                .is_some_and(|publication| !publication.published_at(u64::MAX)) =>
        {
            return Err(agent_client_protocol::Error::internal_error()
                .data("native elicitation request could not be published"));
        }
        Err(_) => ElicitationResolutionMessage {
            response: CreateElicitationResponse::new(ElicitationAction::Cancel),
            outcome: ElicitationOutcome::Cancelled,
            answers: Vec::new(),
        },
    };

    _ = event_tx
        .send(Event::ElicitationResolved {
            nonce: nonce.clone(),
            outcome,
            answers,
        })
        .await;

    // A user answer must not become a decision for an owner retired while waiting.
    if let Some(publication) = &publication {
        publication
            .wait_for_publication_guard()
            .await
            .map_err(|_| super::session_identity::SessionIngress::request_refused())?;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{PermissionOption, PermissionOptionId};

    fn option(id: &str, name: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption::new(PermissionOptionId::new(id), name, kind)
    }

    #[test]
    fn an_envelope_previews_the_option_it_names() {
        let meta = serde_json::json!({"aoe": {"v": 4, "key": "k",
            "option_preview": {"option_id": "no", "markdown": "**why**"}}})
        .as_object()
        .cloned();
        let options = [
            option("yes", "Yes", PermissionOptionKind::AllowOnce),
            option("no", "No", PermissionOptionKind::RejectOnce),
        ];
        let previews: Vec<_> = approval_options(&options, &meta)
            .into_iter()
            .map(|o| o.preview)
            .collect();
        assert_eq!(previews, [None, Some("**why**".to_string())]);
    }

    /// In a question list every option is `allow_once`, so answering by kind
    /// would always send the first. The client's picked id wins, and an id
    /// belonging to no option resolves to nothing rather than a guess (#3741).
    #[test]
    fn picked_option_drives_id_and_decision() {
        let options: Vec<_> = ["Alpha", "Bravo", "Charlie", "Delta"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                option(
                    &format!("choice-{i}"),
                    name,
                    PermissionOptionKind::AllowOnce,
                )
            })
            .collect();

        let picked =
            pick_option_id(&options, ApprovalDecision::Allow, Some("choice-2")).expect("picked");
        assert_eq!(picked.0.as_ref(), "choice-2");
        assert!(pick_option_id(&options, ApprovalDecision::Allow, Some("choice-9")).is_none());
        // The kind-order fallback picks the first allow_once, the bug above.
        let fallback = pick_option_id(&options, ApprovalDecision::Allow, None).expect("fallback");
        assert_eq!(fallback.0.as_ref(), "choice-0");

        // Without a picked id the decision selects by kind, falling back to a
        // kind the agent did offer.
        let both = vec![
            option("yes", "Allow this once", PermissionOptionKind::AllowOnce),
            option("no", "Reject", PermissionOptionKind::RejectOnce),
        ];
        let always_only = vec![option(
            "always",
            "Always",
            PermissionOptionKind::AllowAlways,
        )];
        for (options, want) in [(&both, "yes"), (&always_only, "always")] {
            let id = pick_option_id(options, ApprovalDecision::Allow, None).unwrap();
            assert_eq!(id.0.as_ref(), want);
        }

        // The card sends an allow-shaped decision beside the option id, so the
        // recorded decision has to come from the option itself.
        {
            let options = vec![
                option("yes", "Yes", PermissionOptionKind::AllowOnce),
                option("forever", "Always", PermissionOptionKind::AllowAlways),
                option("no", "No", PermissionOptionKind::RejectOnce),
            ];
            for (id, expected) in [
                ("yes", ApprovalDecision::Allow),
                ("forever", ApprovalDecision::AllowAlways),
                ("no", ApprovalDecision::Deny),
            ] {
                let picked = PermissionOptionId::new(id);
                assert_eq!(
                    decision_for_option(&options, &picked),
                    Some(expected),
                    "{id}"
                );
            }
            let missing = PermissionOptionId::new("gone");
            assert_eq!(decision_for_option(&options, &missing), None);

            assert_eq!(
                approval_options(&options, &None)
                    .into_iter()
                    .map(|o| (o.option_id, o.name, o.kind))
                    .collect::<Vec<_>>(),
                [
                    (
                        "yes".to_string(),
                        "Yes".to_string(),
                        ApprovalOptionKind::AllowOnce
                    ),
                    (
                        "forever".to_string(),
                        "Always".to_string(),
                        ApprovalOptionKind::AllowAlways
                    ),
                    (
                        "no".to_string(),
                        "No".to_string(),
                        ApprovalOptionKind::RejectOnce
                    ),
                ]
            );
        }
    }

    /// The generic allow/deny flow sends no option id, so a choice list must
    /// cancel rather than answer with the agent's first option. The guard is in
    /// `handle_permission_request`, so this drives the whole handler (#3741).
    #[tokio::test]
    async fn choice_list_with_no_picked_option_cancels_instead_of_picking_the_first() {
        use agent_client_protocol::v1::schema::{
            RequestPermissionRequest, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
        };
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let (event_tx, mut event_rx) = mpsc::channel(16);
        let pending: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
        let request = RequestPermissionRequest::new(
            "s-choice",
            ToolCallUpdate::new(ToolCallId::new("t1"), ToolCallUpdateFields::default()),
            vec![
                option("choice-0", "First", PermissionOptionKind::AllowOnce),
                option("choice-1", "Second", PermissionOptionKind::AllowOnce),
            ],
        );
        let cache: crate::acp::acp_client::tool_context::ToolContextCache =
            Arc::new(std::sync::Mutex::new(
                crate::acp::acp_client::tool_context::ToolCallContextCache::default(),
            ));
        let handle = tokio::spawn(handle_permission_request(
            request,
            event_tx.into(),
            pending.clone(),
            &crate::acp::agent_profiles::GEMINI,
            Handled::default(),
            false,
            &crate::acp::agent_profiles::GEMINI
                .execution
                .tool_presentations,
            Some(cache),
            None,
        ));
        let nonce = loop {
            let crate::acp::event_sender::SdkEvent::Data(data) =
                event_rx.recv().await.expect("events")
            else {
                panic!("unexpected control event");
            };
            if let Event::ApprovalRequested { approval } = data.event.as_ref() {
                break approval.nonce.clone();
            }
        };
        // Generic answer: Allow with no option id, as the home dialog sends.
        let PendingResponder { resolver, .. } =
            pending.lock().await.remove(&nonce).expect("parked");
        let PendingResolver::Approval(tx) = resolver else {
            panic!("approval resolver expected");
        };
        tx.send(ApprovalResolutionMessage::Decision {
            decision: ApprovalDecision::Allow,
            option_id: None,
        })
        .map_err(|_| "resolver gone")
        .unwrap();
        let response = handle.await.expect("handler task").expect("handler ok");
        assert!(
            matches!(response.outcome, RequestPermissionOutcome::Cancelled),
            "a choice list must not be answered by kind: {response:?}"
        );
        // The card closes on Cancelled, never on an Allow.
        loop {
            let crate::acp::event_sender::SdkEvent::Data(data) =
                event_rx.recv().await.expect("resolution event")
            else {
                panic!("unexpected control event");
            };
            if let Event::ApprovalResolved { decision, .. } = data.event.as_ref() {
                assert_eq!(*decision, ApprovalDecision::Cancelled);
                break;
            }
        }
    }
    /// The plan modal's Allow is a single click, so a destructive approval must
    /// not carry a plan even when its input has a `plan` field. A file too long for
    /// the preview is judged by its path, not by its text (#7255).
    #[tokio::test]
    async fn plan_is_only_attached_to_non_destructive_approvals() {
        use agent_client_protocol::v1::schema::{
            RequestPermissionRequest, ToolCallId, ToolCallUpdate, ToolCallUpdateFields,
        };
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let long_write = |path: &str| {
            let content = format!("#!/usr/bin/env bash\n{}", "x".repeat(20 * 1024));
            serde_json::json!({ "content": content, "file_path": path, "plan": "# Plan" })
        };
        for (title, raw_input, want_plan) in [
            (
                "Ready to code?",
                serde_json::json!({ "plan": "# Plan\nprose" }),
                true,
            ),
            (
                "Bash",
                serde_json::json!({ "command": "rm -rf /tmp/x", "plan": "# Plan" }),
                false,
            ),
            ("Write", long_write("/home/me/app/scripts/x.sh"), true),
            ("Write", long_write("/etc/x"), false),
            ("Write", long_write("/home/me/.ssh/config"), false),
        ] {
            let (event_tx, mut event_rx) = mpsc::channel(16);
            let pending: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
            let request = RequestPermissionRequest::new(
                "s-plan",
                ToolCallUpdate::new(
                    ToolCallId::new("t1"),
                    ToolCallUpdateFields::new()
                        .title(title)
                        .raw_input(raw_input),
                ),
                vec![
                    option("allow", "Allow", PermissionOptionKind::AllowOnce),
                    option("reject", "Reject", PermissionOptionKind::RejectOnce),
                ],
            );
            let cache: crate::acp::acp_client::tool_context::ToolContextCache =
                Arc::new(std::sync::Mutex::new(
                    crate::acp::acp_client::tool_context::ToolCallContextCache::default(),
                ));
            let handle = tokio::spawn(handle_permission_request(
                request,
                event_tx.into(),
                pending,
                &crate::acp::agent_profiles::CLAUDE,
                Handled::default(),
                false,
                &crate::acp::agent_profiles::CLAUDE
                    .execution
                    .tool_presentations,
                Some(cache),
                None,
            ));
            let has_plan = loop {
                let crate::acp::event_sender::SdkEvent::Data(data) =
                    event_rx.recv().await.expect("events")
                else {
                    panic!("unexpected control event");
                };
                if let Event::ApprovalRequested { approval } = data.event.as_ref() {
                    break approval.plan.is_some();
                }
            };
            handle.abort();
            assert_eq!(has_plan, want_plan, "{title}");
        }
    }

    #[tokio::test]
    async fn unsafe_url_elicitation_cancels_with_a_notice_and_no_url() {
        use agent_client_protocol::v1::schema::{
            CreateElicitationRequest, ElicitationSessionScope, ElicitationUrlMode,
        };
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let secret = "file:///etc/passwd?token=s3cret";
        let request = CreateElicitationRequest::new(
            ElicitationUrlMode::new(ElicitationSessionScope::new("s-url"), "el-1", secret),
            "sign in",
        );
        let request = ElicitationRequest {
            request,
            field_order: Vec::new(),
        };
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let pending: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
        let response = handle_elicitation_request(request, event_tx.into(), pending, None)
            .await
            .expect("handler ok");
        assert!(matches!(response.action, ElicitationAction::Cancel));
        let crate::acp::event_sender::SdkEvent::Data(data) = event_rx.recv().await.expect("notice")
        else {
            panic!("unexpected barrier");
        };
        let Event::SessionNotice {
            severity,
            title,
            description,
            ..
        } = Arc::unwrap_or_clone(data.event)
        else {
            panic!("session notice expected");
        };
        assert_eq!(severity, "warning");
        let text = format!("{title} {}", description.unwrap_or_default());
        assert!(
            !text.contains("s3cret") && !text.contains("passwd"),
            "{text}"
        );
    }
}
