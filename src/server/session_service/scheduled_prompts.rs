use serde::Deserialize;

use std::sync::Arc;

use super::{
    evict_oldest_settled, prompt_receipt_key, PendingPromptOutcome, PromptReceipt,
    PromptReceiptScope, QueuePersistFailed, SandboxRefusal, SendTurnContext, SendTurnRequest,
    SessionCaller, SessionService, Undo, MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES,
    SCHEDULED_PROMPT_RECEIPT_PREFIX,
};
use crate::session::{Instance, ScheduledPrompt};
use crate::time::Timestamp;

pub(crate) const DEFERRED_RATE_LIMIT_REPLAY: &str = "rate_limit_replay_deferred";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum ScheduledPromptAction {
    Create {
        id: String,
        text: String,
        due_at: Option<Timestamp>,
        #[serde(default)]
        retry: bool,
    },
    Edit {
        id: String,
        text: String,
        due_at: Option<Timestamp>,
        expected_text: String,
        expected_due_at: Option<Timestamp>,
    },
    /// Releases a prompt whose delivery has not started.
    SendNow {
        id: String,
        expected_text: String,
        expected_due_at: Option<Timestamp>,
    },
    /// Releases a prompt whose earlier delivery could not be confirmed.
    RetrySend {
        id: String,
        delivery_attempt: Option<uuid::Uuid>,
    },
    Cancel {
        id: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScheduledPromptError {
    NotFound,
    InvalidId,
    Empty,
    TooLarge,
    Full,
    Conflict,
    UnknownSave,
    /// The prompt's delivery state no longer matches the action.
    Stale,
    /// The message would wait for a worker that may not start.
    Sandbox(SandboxRefusal),
    NotPersisted,
}

fn next_due(prompts: &[ScheduledPrompt], now: Timestamp) -> Option<&ScheduledPrompt> {
    prompts
        .iter()
        .filter(|prompt| !prompt.delivery_started)
        .filter_map(|prompt| Some((prompt.due_at?, prompt)))
        .filter(|(due_at, _)| *due_at <= now)
        .min_by_key(|(due_at, _)| *due_at)
        .map(|(_, prompt)| prompt)
}

fn usable_session(inst: &Instance) -> bool {
    inst.is_structured() && !inst.is_trashed() && inst.terminal_handoff.is_none()
}

impl SessionService {
    /// Keep a previously saved continuation when a scheduled wake has replay disabled.
    pub(crate) async fn defer_rate_limit_continuation(self: &Arc<Self>, id: &str) -> bool {
        self.hold_synthesized_quota_replay(
            id,
            "Automatic replay is disabled.",
            DEFERRED_RATE_LIMIT_REPLAY,
        )
        .await
    }

    pub(crate) async fn skip_legacy_quota_replay(self: &Arc<Self>, id: &str) -> bool {
        self.hold_synthesized_quota_replay(
            id,
            "The interrupted message could not be verified and was not sent again.",
            crate::acp::event_store::LEGACY_REPLAY_SKIPPED_NOTICE,
        )
        .await
    }

    async fn hold_synthesized_quota_replay(
        self: &Arc<Self>,
        id: &str,
        reason: &'static str,
        code: &'static str,
    ) -> bool {
        if !self.instances.read().await.iter().any(|row| {
            row.id == id
                && row
                    .pending_initial_turn
                    .as_ref()
                    .is_some_and(|turn| turn.synthesized && turn.error.is_none())
        }) {
            return true;
        }
        self.mutate_instance_persisted_with(id, |inst, _| {
            let Some(turn) = inst
                .pending_initial_turn
                .as_mut()
                .filter(|turn| turn.synthesized && turn.error.is_none())
            else {
                return ((), None);
            };
            let key = turn.key();
            turn.error = Some(reason.into());
            turn.error_code = Some(code.into());
            let undo: Undo = Box::new(move |inst| {
                if let Some(turn) = inst
                    .pending_initial_turn
                    .as_mut()
                    .filter(|turn| turn.key() == key)
                {
                    turn.error = None;
                    turn.error_code = None;
                }
            });
            ((), Some(undo))
        })
        .await
        .is_some_and(|(_, saved)| saved.is_ok())
    }

    pub(crate) async fn scheduled_prompts(&self, id: &str) -> Option<Vec<ScheduledPrompt>> {
        self.instances
            .read()
            .await
            .iter()
            .find(|inst| inst.id == id && usable_session(inst))
            .map(|inst| inst.scheduled_prompts.clone())
    }

    pub(crate) async fn update_scheduled_prompt(
        self: &Arc<Self>,
        id: &str,
        action: ScheduledPromptAction,
    ) -> Result<Vec<ScheduledPrompt>, ScheduledPromptError> {
        let _submission = self
            .prompt_submission_for_session(id)
            .await
            .ok_or(ScheduledPromptError::NotFound)?;
        if matches!(
            self.pending_prompt_outcome(id),
            Some(PendingPromptOutcome::Scheduled { .. })
        ) {
            self.flush_prompt_outcome(id)
                .await
                .map_err(|_| ScheduledPromptError::NotPersisted)?;
        }
        let refused = match action {
            ScheduledPromptAction::Cancel { .. } => None,
            _ => self.undeliverable_message(id).await,
        };
        self.persist_scheduled_prompts(id, |inst| {
            if !usable_session(inst) {
                return Err(ScheduledPromptError::NotFound);
            }
            let previous = refused.map(|refused| (refused, inst.scheduled_prompts.clone()));
            let sends = matches!(action, ScheduledPromptAction::SendNow { .. });
            apply_action(inst, action)?;
            // A repeated save changes nothing, so it still reports the row it made.
            if let Some((refused, previous)) = previous {
                if sends || inst.scheduled_prompts != previous {
                    inst.scheduled_prompts = previous;
                    return Err(ScheduledPromptError::Sandbox(refused));
                }
            }
            Ok(inst.scheduled_prompts.clone())
        })
        .await
    }

    pub(super) async fn settle_scheduled_prompt(
        self: &Arc<Self>,
        id: &str,
        prompt_id: &str,
    ) -> Result<(), QueuePersistFailed> {
        self.persist_scheduled_prompts(id, |inst| {
            retire_prompt(inst, prompt_id, PromptReceipt::Delivered);
            Ok(())
        })
        .await
        .map_err(|_| QueuePersistFailed::Unconfirmed)
    }

    pub(super) async fn claim_scheduled_delivery(
        self: &Arc<Self>,
        id: &str,
        prompt_id: &str,
    ) -> Result<(), ScheduledPromptError> {
        self.persist_scheduled_prompts(id, |inst| {
            let entry = find_with_delivery(&mut inst.scheduled_prompts, prompt_id, false)?;
            entry.delivery_started = true;
            entry.delivery_attempt = Some(uuid::Uuid::new_v4());
            Ok(())
        })
        .await
    }

    async fn persist_scheduled_prompts<T: Send + 'static>(
        self: &Arc<Self>,
        id: &str,
        update: impl FnOnce(&mut Instance) -> Result<T, ScheduledPromptError>,
    ) -> Result<T, ScheduledPromptError> {
        let (result, persisted) = self
            .mutate_instance_persisted_with(id, |inst, _| {
                let previous = inst.scheduled_prompts.clone();
                let receipts = inst.prompt_receipts.clone();
                let result = update(inst);
                let undo: Undo = Box::new(move |inst| {
                    inst.scheduled_prompts = previous;
                    inst.prompt_receipts = receipts;
                });
                (result, Some(undo))
            })
            .await
            .ok_or(ScheduledPromptError::NotFound)?;
        let result = result?;
        persisted.map_err(|_| ScheduledPromptError::NotPersisted)?;
        Ok(result)
    }

    pub(crate) async fn drain_scheduled_prompt(self: &Arc<Self>, id: &str) {
        use crate::daemon::AcpWorkerState;

        let Some(_claim) = self.claim_pending_drain(id) else {
            return;
        };
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        if self.work.shutdown.is_cancelled() {
            return;
        }
        let (prompt, dormant) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances
                .iter()
                .find(|inst| inst.id == id && usable_session(inst))
            else {
                return;
            };
            if inst.is_archived()
                || inst.is_snoozed()
                || inst.status == crate::session::Status::Stopped
                || inst
                    .pending_initial_turn
                    .as_ref()
                    .is_some_and(|turn| self.turn_is_deliverable(id, turn))
            {
                return;
            }
            (
                next_due(&inst.scheduled_prompts, Timestamp::now()).cloned(),
                inst.is_idle_dormant(),
            )
        };
        let Some(prompt) = prompt else { return };
        if crate::process::worker_registry::stop_requested(id) {
            return;
        }
        let Ok(control) = self.fold_control_state(id).await else {
            return;
        };
        match self.acp_supervisor.worker_state(id).await {
            AcpWorkerState::Running if control.accepts_queue_drain() => {}
            AcpWorkerState::Absent if dormant && control.accepts_dormant_queue_wake() => {
                self.wake_dormant_for_queue_drain(id).await;
                return;
            }
            _ => return,
        }
        let Some(classified) = self.agent_profile(id, None).await else {
            return;
        };
        if classified.execution.is_clear_command(&prompt.text)
            && control.has_active_background_agent()
        {
            return;
        }

        if let Err(error) = self
            .send_turn_inner(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    resume_reservation: None,
                    text: &prompt.text,
                    attachments: &[],
                    woke_idle_dormant: false,
                    // Ordinary queue clients settle optimistic prompts using transcript IDs.
                    prompt_ids: Vec::new(),
                    synthesized: false,
                    origin: crate::daemon::PromptOrigin::Dashboard,
                    origin_session: None,
                    no_revive: true,
                },
                SendTurnContext {
                    classified_as: Some(classified),
                    scheduled_prompt_id: Some(&prompt.id),
                    ..Default::default()
                },
            )
            .await
        {
            tracing::debug!(session = %id, prompt = %prompt.id, %error, "scheduled prompt handoff did not settle");
        }
    }
}

fn find_prompt<'a>(
    prompts: &'a mut [ScheduledPrompt],
    id: &str,
) -> Result<&'a mut ScheduledPrompt, ScheduledPromptError> {
    prompts
        .iter_mut()
        .find(|entry| entry.id == id)
        .ok_or(ScheduledPromptError::NotFound)
}

fn find_with_delivery<'a>(
    prompts: &'a mut [ScheduledPrompt],
    id: &str,
    delivery_started: bool,
) -> Result<&'a mut ScheduledPrompt, ScheduledPromptError> {
    let entry = find_prompt(prompts, id)?;
    if entry.delivery_started != delivery_started {
        return Err(ScheduledPromptError::Stale);
    }
    Ok(entry)
}

fn validate_text(text: &str) -> Result<(), ScheduledPromptError> {
    if text.len() > MAX_QUEUED_TEXT_BYTES {
        return Err(ScheduledPromptError::TooLarge);
    }
    if text.trim().is_empty() {
        return Err(ScheduledPromptError::Empty);
    }
    Ok(())
}

fn scheduled_receipt_key(id: &str) -> String {
    format!(
        "{SCHEDULED_PROMPT_RECEIPT_PREFIX}{}",
        prompt_receipt_key(id)
    )
}

fn scheduled_receipt(inst: &Instance, id: &str) -> Option<PromptReceipt> {
    inst.prompt_receipts
        .as_ref()?
        .get(&scheduled_receipt_key(id))
        .copied()
}

fn retire_prompt(inst: &mut Instance, id: &str, receipt: PromptReceipt) {
    inst.scheduled_prompts.retain(|entry| entry.id != id);
    let receipts = inst.prompt_receipts.get_or_insert_with(Default::default);
    receipts.insert(scheduled_receipt_key(id), receipt);
    evict_oldest_settled(receipts, PromptReceiptScope::Scheduled);
}

fn apply_action(
    inst: &mut Instance,
    action: ScheduledPromptAction,
) -> Result<(), ScheduledPromptError> {
    let prompts = &mut inst.scheduled_prompts;
    match action {
        ScheduledPromptAction::Create {
            id,
            text,
            due_at,
            retry,
        } => {
            validate_text(&text)?;
            if id.is_empty()
                || id.len() > 80
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(ScheduledPromptError::InvalidId);
            }
            if let Some(existing) = prompts.iter().find(|entry| entry.id == id) {
                return if existing.text == text && existing.due_at == due_at {
                    Ok(())
                } else {
                    Err(ScheduledPromptError::Conflict)
                };
            }
            if scheduled_receipt(inst, &id).is_some() {
                return Ok(());
            }
            if retry {
                return Err(ScheduledPromptError::UnknownSave);
            }
            if inst.scheduled_prompts.len() >= MAX_QUEUED_PROMPTS_PER_SESSION {
                return Err(ScheduledPromptError::Full);
            }
            inst.scheduled_prompts.push(ScheduledPrompt {
                id,
                text,
                due_at,
                delivery_started: false,
                delivery_attempt: None,
            });
        }
        ScheduledPromptAction::Edit {
            id,
            text,
            due_at,
            expected_text,
            expected_due_at,
        } => {
            validate_text(&text)?;
            let entry = find_unchanged_prompt(prompts, &id, &expected_text, expected_due_at)?;
            entry.text = text;
            entry.due_at = due_at;
        }
        ScheduledPromptAction::SendNow {
            id,
            expected_text,
            expected_due_at,
        } => {
            let entry = find_unchanged_prompt(prompts, &id, &expected_text, expected_due_at)?;
            let now = Timestamp::now();
            entry.due_at = Some(entry.due_at.map_or(now, |due| due.min(now)));
        }
        ScheduledPromptAction::RetrySend {
            id,
            delivery_attempt,
        } => {
            if scheduled_receipt(inst, &id).is_some() {
                return Err(ScheduledPromptError::Stale);
            }
            let entry = find_with_delivery(&mut inst.scheduled_prompts, &id, true)?;
            if entry.delivery_attempt != delivery_attempt {
                return Err(ScheduledPromptError::Stale);
            }
            entry.due_at = Some(Timestamp::now());
            entry.delivery_started = false;
            entry.delivery_attempt = None;
        }
        ScheduledPromptAction::Cancel { id } => {
            find_prompt(prompts, &id)?;
            retire_prompt(inst, &id, PromptReceipt::Cleared);
        }
    }
    Ok(())
}

pub(crate) fn has_due_prompt(inst: &Instance, now: Timestamp) -> bool {
    next_due(&inst.scheduled_prompts, now).is_some()
}

fn find_unchanged_prompt<'a>(
    prompts: &'a mut [ScheduledPrompt],
    id: &str,
    text: &str,
    due_at: Option<Timestamp>,
) -> Result<&'a mut ScheduledPrompt, ScheduledPromptError> {
    let entry = find_with_delivery(prompts, id, false)?;
    if entry.text == text && entry.due_at == due_at {
        Ok(entry)
    } else {
        Err(ScheduledPromptError::Stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_future_and_uncertain_prompts_wait_until_explicitly_released() {
        let now = Timestamp::now();
        let create = |id: u128, due_at| ScheduledPromptAction::Create {
            id: uuid::Uuid::from_u128(id).to_string(),
            text: format!("prompt {id}"),
            due_at,
            retry: false,
        };
        let mut inst = Instance::new("scheduled", "/tmp");
        apply_action(&mut inst, create(1, None)).unwrap();
        apply_action(
            &mut inst,
            create(2, Some(now + crate::time::Duration::minutes(5))),
        )
        .unwrap();
        apply_action(&mut inst, create(3, Some(now))).unwrap();
        inst.scheduled_prompts[2].delivery_started = true;
        assert!(next_due(&inst.scheduled_prompts, now).is_none());

        let id = inst.scheduled_prompts[0].id.clone();
        apply_action(
            &mut inst,
            ScheduledPromptAction::SendNow {
                id: id.clone(),
                expected_text: "prompt 1".into(),
                expected_due_at: None,
            },
        )
        .unwrap();
        assert_eq!(
            next_due(&inst.scheduled_prompts, Timestamp::now())
                .unwrap()
                .id,
            id
        );
        apply_action(&mut inst, ScheduledPromptAction::Cancel { id }).unwrap();
        apply_action(&mut inst, create(1, None)).unwrap();
        assert_eq!(inst.scheduled_prompts.len(), 2);
        assert_eq!(
            next_due(
                &inst.scheduled_prompts,
                now + crate::time::Duration::minutes(6)
            )
            .unwrap()
            .text,
            "prompt 2"
        );
    }

    #[test]
    fn retry_create_requires_the_saved_row_or_its_receipt() {
        let mut inst = Instance::new("scheduled", "/tmp");
        let create = |retry| ScheduledPromptAction::Create {
            id: "p".into(),
            text: "check".into(),
            due_at: None,
            retry,
        };
        assert_eq!(
            apply_action(&mut inst, create(true)),
            Err(ScheduledPromptError::UnknownSave)
        );
        assert!(inst.scheduled_prompts.is_empty());
        apply_action(&mut inst, create(false)).unwrap();
        apply_action(&mut inst, create(true)).unwrap();
        assert_eq!(inst.scheduled_prompts.len(), 1);
        apply_action(&mut inst, ScheduledPromptAction::Cancel { id: "p".into() }).unwrap();
        apply_action(&mut inst, create(true)).unwrap();
        inst.prompt_receipts = None; // The receipt could have been evicted by later sends.
        assert_eq!(
            apply_action(&mut inst, create(true)),
            Err(ScheduledPromptError::UnknownSave)
        );
        assert!(inst.scheduled_prompts.is_empty());
    }

    #[test]
    fn send_now_keeps_the_order_of_overdue_prompts() {
        let mut inst = Instance::new("scheduled", "/tmp");
        let now = Timestamp::now();
        for (id, minutes) in [("first", 2), ("second", 1)] {
            apply_action(
                &mut inst,
                ScheduledPromptAction::Create {
                    id: id.into(),
                    text: id.into(),
                    due_at: Some(now - crate::time::Duration::minutes(minutes)),
                    retry: false,
                },
            )
            .unwrap();
        }
        apply_action(
            &mut inst,
            ScheduledPromptAction::SendNow {
                id: "first".into(),
                expected_text: "first".into(),
                expected_due_at: Some(now - crate::time::Duration::minutes(2)),
            },
        )
        .unwrap();
        assert_eq!(next_due(&inst.scheduled_prompts, now).unwrap().id, "first");
    }

    #[test]
    fn actions_require_the_delivery_state_the_client_observed() {
        let attempt = uuid::Uuid::new_v4();
        let prompt = |delivery_started: bool| ScheduledPrompt {
            id: "p".to_string(),
            text: "check".to_string(),
            due_at: None,
            delivery_started,
            delivery_attempt: delivery_started.then_some(attempt),
        };
        let send_now = || ScheduledPromptAction::SendNow {
            id: "p".into(),
            expected_text: "check".into(),
            expected_due_at: None,
        };
        let retry = |delivery_attempt| ScheduledPromptAction::RetrySend {
            id: "p".into(),
            delivery_attempt,
        };
        let edit = || ScheduledPromptAction::Edit {
            id: "p".into(),
            text: "changed".into(),
            due_at: None,
            expected_text: "check".into(),
            expected_due_at: None,
        };
        let cases = [
            (false, retry(None), Err(ScheduledPromptError::Stale)),
            (true, send_now(), Err(ScheduledPromptError::Stale)),
            (true, edit(), Err(ScheduledPromptError::Stale)),
            (
                true,
                retry(Some(uuid::Uuid::new_v4())),
                Err(ScheduledPromptError::Stale),
            ),
            (false, send_now(), Ok(())),
            (true, retry(Some(attempt)), Ok(())),
            (false, edit(), Ok(())),
        ];
        for (started, action, expected) in cases {
            let mut inst = Instance::new("scheduled", "/tmp");
            inst.scheduled_prompts.push(prompt(started));
            let before = inst.scheduled_prompts.clone();
            assert_eq!(apply_action(&mut inst, action), expected);
            if expected.is_err() {
                assert_eq!(inst.scheduled_prompts, before);
            } else {
                assert!(!inst.scheduled_prompts[0].delivery_started);
            }
        }
        let mut inst = Instance::new("scheduled", "/tmp");
        inst.scheduled_prompts.push(prompt(false));
        for edited in [
            ScheduledPromptAction::Edit {
                id: "p".into(),
                text: "changed".into(),
                due_at: None,
                expected_text: "check".into(),
                expected_due_at: None,
            },
            ScheduledPromptAction::Edit {
                id: "p".into(),
                text: "check".into(),
                due_at: Some(Timestamp::now()),
                expected_text: "changed".into(),
                expected_due_at: None,
            },
        ] {
            apply_action(&mut inst, edited).unwrap();
            let before = inst.scheduled_prompts.clone();
            assert_eq!(
                apply_action(&mut inst, send_now()),
                Err(ScheduledPromptError::Stale)
            );
            assert_eq!(inst.scheduled_prompts, before);
            assert_eq!(
                apply_action(&mut inst, edit()),
                Err(ScheduledPromptError::Stale)
            );
            assert_eq!(inst.scheduled_prompts, before);
        }
    }

    /// A Send now clicked before a drain claimed the prompt must not reset the
    /// claim once the drain releases the session.
    #[tokio::test]
    async fn a_stale_send_now_waits_for_the_drain_and_is_refused() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("scheduled-stale", "/tmp/aoe-scheduled-stale");
        inst.id = "sess-scheduled-stale".to_string();
        inst.runtime = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = "default".into();
        crate::session::Storage::new_unwatched(&inst.source_profile)
            .unwrap()
            .update(|instances, _| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let service = Arc::clone(&state.session_service);
        let due_at = Some(Timestamp::now());
        service
            .update_scheduled_prompt(
                &id,
                ScheduledPromptAction::Create {
                    id: "p".into(),
                    text: "check".into(),
                    due_at,
                    retry: false,
                },
            )
            .await
            .expect("create");

        // Stand in for a drain that holds the session and has claimed the prompt.
        let delivering = service.prompt_submission(&id).await;
        let mut claims = service.watch_submission_claims();
        service
            .instances
            .write()
            .await
            .iter_mut()
            .find(|inst| inst.id == id)
            .unwrap()
            .scheduled_prompts[0]
            .delivery_started = true;

        let send_now = service.update_scheduled_prompt(
            &id,
            ScheduledPromptAction::SendNow {
                id: "p".into(),
                expected_text: "check".into(),
                expected_due_at: due_at,
            },
        );
        tokio::pin!(send_now);
        assert!(futures_util::poll!(&mut send_now).is_pending());
        assert_eq!(claims.try_recv().expect("contender reached claim"), id);
        drop(delivering);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), send_now)
            .await
            .expect("the action lands once the drain releases the session");
        assert_eq!(result, Err(ScheduledPromptError::Stale));
        let prompts = service.scheduled_prompts(&id).await.unwrap();
        assert!(prompts[0].delivery_started);
    }
}
