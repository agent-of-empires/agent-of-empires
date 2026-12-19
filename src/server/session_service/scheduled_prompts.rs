use serde::Deserialize;

use std::sync::Arc;

use super::{
    evict_oldest_settled, prompt_receipt, prompt_receipt_key, PendingDrainGuard, PromptReceipt,
    SendTurnRequest, SessionCaller, SessionService, Undo, MAX_QUEUED_PROMPTS_PER_SESSION,
    MAX_QUEUED_TEXT_BYTES,
};
use crate::session::{Instance, ScheduledPrompt};
use crate::time::Timestamp;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum ScheduledPromptAction {
    Create {
        id: String,
        text: String,
        due_at: Option<Timestamp>,
    },
    Edit {
        id: String,
        text: String,
        due_at: Option<Timestamp>,
    },
    /// Releases a prompt whose delivery has not started.
    SendNow {
        id: String,
    },
    /// Releases a prompt whose earlier delivery could not be confirmed.
    RetrySend {
        id: String,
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
    /// The prompt's delivery state no longer matches the action.
    Stale,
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
        self.persist_scheduled_prompts(id, |inst| {
            apply_action(inst, action)?;
            Ok(inst.scheduled_prompts.clone())
        })
        .await
    }

    async fn persist_scheduled_prompts<T: Send + 'static>(
        self: &Arc<Self>,
        id: &str,
        update: impl FnOnce(&mut Instance) -> Result<T, ScheduledPromptError>,
    ) -> Result<T, ScheduledPromptError> {
        let (result, persisted) = self
            .mutate_instance_persisted_with(id, false, |inst| {
                if !usable_session(inst) {
                    return (Err(ScheduledPromptError::NotFound), None);
                }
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
        {
            let mut drains = self
                .pending_drains
                .lock()
                .expect("pending_drains mutex poisoned");
            if !drains.insert(id.to_string()) {
                return;
            }
        }
        let _claim = PendingDrainGuard {
            service: Arc::clone(self),
            id: id.to_string(),
        };
        let Some(_submission) = self.prompt_submission_for_session(id).await else {
            return;
        };
        let (prompt, dormant) = {
            let instances = self.instances.read().await;
            let Some(inst) = instances
                .iter()
                .find(|inst| inst.id == id && usable_session(inst))
            else {
                return;
            };
            if inst.is_archived() || inst.is_snoozed() {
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
        let control = self.fold_control_state(id).await;
        if !control.accepts_queue_drain() {
            return;
        }
        if !self.acp_supervisor.is_running(id).await {
            if dormant {
                self.wake_dormant_for_queue_drain(id).await;
            }
            return;
        }
        let Some(classified) = self.agent_profile(id, None).await else {
            return;
        };
        if classified.profile.is_clear_command(&prompt.text)
            && control.has_active_background_agent()
        {
            return;
        }

        // The claim survives a crash between publishing and forwarding. An uncertain
        // delivery stays visible for manual review instead of replaying automatically.
        let claim_id = prompt.id.clone();
        if self
            .persist_scheduled_prompts(id, |inst| {
                let entry = find_prompt(&mut inst.scheduled_prompts, &claim_id)?;
                entry.delivery_started = true;
                Ok(())
            })
            .await
            .is_err()
        {
            return;
        }

        let delivery = self
            .send_classified_turn(
                &SessionCaller::User,
                id,
                SendTurnRequest {
                    resume_authority: crate::process::worker_registry::ResumeAuthority::Automatic,
                    text: &prompt.text,
                    attachments: &[],
                    woke_idle_dormant: false,
                    prompt_ids: vec![prompt.id.clone()],
                    synthesized: false,
                    origin: crate::daemon::PromptOrigin::Dashboard,
                    origin_session: None,
                    no_revive: true,
                },
                Some(classified),
            )
            .await;

        let result = match delivery {
            Ok(_) => {
                self.persist_scheduled_prompts(id, |inst| {
                    retire_prompt(inst, &prompt.id, PromptReceipt::Delivered)
                })
                .await
            }
            Err(error) if !error.published() => {
                self.persist_scheduled_prompts(id, |inst| {
                    find_prompt(&mut inst.scheduled_prompts, &prompt.id)?.delivery_started = false;
                    Ok(())
                })
                .await
            }
            Err(_) => return,
        };
        if let Err(error) = result {
            tracing::warn!(session = %id, prompt = %prompt.id, ?error, "could not settle scheduled prompt");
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
    // A dispatch outcome can replace or remove the receipt keyed by the prompt ID.
    format!("scheduled:{}", prompt_receipt_key(id))
}

fn retire_prompt(
    inst: &mut Instance,
    id: &str,
    receipt: PromptReceipt,
) -> Result<(), ScheduledPromptError> {
    let index = inst
        .scheduled_prompts
        .iter()
        .position(|entry| entry.id == id)
        .ok_or(ScheduledPromptError::NotFound)?;
    inst.scheduled_prompts.remove(index);
    let receipts = inst.prompt_receipts.get_or_insert_with(Default::default);
    receipts.insert(scheduled_receipt_key(id), receipt);
    evict_oldest_settled(receipts);
    Ok(())
}

fn apply_action(
    inst: &mut Instance,
    action: ScheduledPromptAction,
) -> Result<(), ScheduledPromptError> {
    let prompts = &mut inst.scheduled_prompts;
    match action {
        ScheduledPromptAction::Create { id, text, due_at } => {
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
            if inst
                .prompt_receipts
                .as_ref()
                .is_some_and(|receipts| receipts.contains_key(&scheduled_receipt_key(&id)))
                || prompt_receipt(inst, &id) == Some(PromptReceipt::Delivered)
            {
                return Ok(());
            }
            if inst.scheduled_prompts.len() >= MAX_QUEUED_PROMPTS_PER_SESSION {
                return Err(ScheduledPromptError::Full);
            }
            inst.scheduled_prompts.push(ScheduledPrompt {
                id,
                text,
                due_at,
                delivery_started: false,
            });
        }
        ScheduledPromptAction::Edit { id, text, due_at } => {
            validate_text(&text)?;
            let entry = find_with_delivery(prompts, &id, false)?;
            entry.text = text;
            entry.due_at = due_at;
        }
        ScheduledPromptAction::SendNow { id } => {
            find_with_delivery(prompts, &id, false)?.due_at = Some(Timestamp::now());
        }
        ScheduledPromptAction::RetrySend { id } => {
            let entry = find_with_delivery(prompts, &id, true)?;
            entry.due_at = Some(Timestamp::now());
            entry.delivery_started = false;
        }
        ScheduledPromptAction::Cancel { id } => retire_prompt(inst, &id, PromptReceipt::Cleared)?,
    }
    Ok(())
}

pub(crate) fn has_due_prompt(inst: &Instance, now: Timestamp) -> bool {
    next_due(&inst.scheduled_prompts, now).is_some()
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
        apply_action(&mut inst, ScheduledPromptAction::SendNow { id: id.clone() }).unwrap();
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
    fn actions_require_the_delivery_state_the_client_observed() {
        let prompt = |delivery_started| ScheduledPrompt {
            id: "p".to_string(),
            text: "check".to_string(),
            due_at: None,
            delivery_started,
        };
        let send_now = || ScheduledPromptAction::SendNow { id: "p".into() };
        let retry = || ScheduledPromptAction::RetrySend { id: "p".into() };
        let edit = || ScheduledPromptAction::Edit {
            id: "p".into(),
            text: "changed".into(),
            due_at: None,
        };
        let cases = [
            (false, retry(), Err(ScheduledPromptError::Stale)),
            (true, send_now(), Err(ScheduledPromptError::Stale)),
            (true, edit(), Err(ScheduledPromptError::Stale)),
            (false, send_now(), Ok(())),
            (true, retry(), Ok(())),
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
    }

    /// A Send now clicked before a drain claimed the prompt must not reset the
    /// claim once the drain releases the session.
    #[tokio::test]
    async fn a_stale_send_now_waits_for_the_drain_and_is_refused() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("scheduled-stale", "/tmp/aoe-scheduled-stale");
        inst.id = "sess-scheduled-stale".to_string();
        inst.view = crate::session::View::Structured;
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
        service
            .update_scheduled_prompt(
                &id,
                ScheduledPromptAction::Create {
                    id: "p".into(),
                    text: "check".into(),
                    due_at: Some(Timestamp::now()),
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

        let send_now =
            service.update_scheduled_prompt(&id, ScheduledPromptAction::SendNow { id: "p".into() });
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
