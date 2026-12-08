use serde::Deserialize;

use std::sync::Arc;

use super::{
    PendingDrainGuard, SendTurnRequest, SessionCaller, SessionService, Undo,
    MAX_QUEUED_PROMPTS_PER_SESSION, MAX_QUEUED_TEXT_BYTES,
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
    SendNow {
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
        self.persist_scheduled_prompts(id, |prompts| {
            apply_action(prompts, action)?;
            Ok(prompts.clone())
        })
        .await
    }

    async fn persist_scheduled_prompts<T: Send + 'static>(
        self: &Arc<Self>,
        id: &str,
        update: impl FnOnce(&mut Vec<ScheduledPrompt>) -> Result<T, ScheduledPromptError>,
    ) -> Result<T, ScheduledPromptError> {
        let (result, persisted) = self
            .mutate_instance_persisted_with(id, false, |inst| {
                if !usable_session(inst) {
                    return (Err(ScheduledPromptError::NotFound), None);
                }
                let previous = inst.scheduled_prompts.clone();
                let result = update(&mut inst.scheduled_prompts);
                let undo: Undo = Box::new(move |inst| inst.scheduled_prompts = previous);
                (result, Some(undo))
            })
            .await
            .ok_or(ScheduledPromptError::NotFound)?;
        let result = result?;
        if persisted {
            Ok(result)
        } else {
            Err(ScheduledPromptError::NotPersisted)
        }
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
            .persist_scheduled_prompts(id, |prompts| {
                let entry = find_prompt(prompts, &claim_id)?;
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
                self.persist_scheduled_prompts(id, |prompts| {
                    prompts.retain(|entry| entry.id != prompt.id);
                    Ok(())
                })
                .await
            }
            Err(error) if !error.published() => {
                self.persist_scheduled_prompts(id, |prompts| {
                    find_prompt(prompts, &prompt.id)?.delivery_started = false;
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

fn validate_text(text: &str) -> Result<(), ScheduledPromptError> {
    if text.len() > MAX_QUEUED_TEXT_BYTES {
        return Err(ScheduledPromptError::TooLarge);
    }
    if text.trim().is_empty() {
        return Err(ScheduledPromptError::Empty);
    }
    Ok(())
}

fn apply_action(
    prompts: &mut Vec<ScheduledPrompt>,
    action: ScheduledPromptAction,
) -> Result<(), ScheduledPromptError> {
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
            if prompts.len() >= MAX_QUEUED_PROMPTS_PER_SESSION {
                return Err(ScheduledPromptError::Full);
            }
            prompts.push(ScheduledPrompt {
                id,
                text,
                due_at,
                delivery_started: false,
            });
        }
        ScheduledPromptAction::Edit { id, text, due_at } => {
            validate_text(&text)?;
            let entry = find_prompt(prompts, &id)?;
            entry.text = text;
            entry.due_at = due_at;
        }
        ScheduledPromptAction::SendNow { id } => {
            let entry = find_prompt(prompts, &id)?;
            entry.due_at = Some(Timestamp::now());
            entry.delivery_started = false;
        }
        ScheduledPromptAction::Cancel { id } => {
            let index = prompts
                .iter()
                .position(|entry| entry.id == id)
                .ok_or(ScheduledPromptError::NotFound)?;
            prompts.remove(index);
        }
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
        let mut prompts = Vec::new();
        apply_action(&mut prompts, create(1, None)).unwrap();
        apply_action(
            &mut prompts,
            create(2, Some(now + crate::time::Duration::minutes(5))),
        )
        .unwrap();
        apply_action(&mut prompts, create(3, Some(now))).unwrap();
        prompts[2].delivery_started = true;
        assert!(next_due(&prompts, now).is_none());

        let id = prompts[0].id.clone();
        apply_action(
            &mut prompts,
            ScheduledPromptAction::SendNow { id: id.clone() },
        )
        .unwrap();
        assert_eq!(next_due(&prompts, Timestamp::now()).unwrap().id, id);
        apply_action(&mut prompts, ScheduledPromptAction::Cancel { id }).unwrap();
        assert_eq!(
            next_due(&prompts, now + crate::time::Duration::minutes(6))
                .unwrap()
                .text,
            "prompt 2"
        );
    }
}
