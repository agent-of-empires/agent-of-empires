//! Runner-owned classification, using the daemon's admission and ordering gates.

use super::aoe_ingress::{AoeIngress, Ingested};
use super::session_identity::SessionIngress;
use crate::acp::aoe_meta::{self, Handled, ProxyHello};
use crate::acp::control_protocol::WakeupLeaseSnapshot;
use agent_client_protocol::v1::schema::{
    SessionId, SessionNotification, SessionUpdate, ToolCallUpdate,
};

#[derive(Default)]
pub(crate) struct RunnerLeaseTracker {
    identity: SessionIngress,
    aoe: AoeIngress,
    revision: u64,
}

impl RunnerLeaseTracker {
    pub(crate) fn initialize(&self, result: &serde_json::Value) {
        let hello = result
            .get("_meta")
            .and_then(serde_json::Value::as_object)
            .and_then(|meta| ProxyHello::from_meta(meta).ok().flatten());
        let handled = hello.as_ref().map_or_else(Handled::default, |hello| {
            hello.handles.iter().copied().collect()
        });
        self.aoe.begin_connection(hello.is_some(), handled);
    }

    pub(crate) fn begin_session(&self, method: &str) {
        self.identity.begin();
        self.aoe.set_loading_history(method == "session/load");
    }

    pub(crate) fn commit_session(&mut self, id: &str) {
        let id = SessionId::from(id.to_owned());
        if self.identity.current().as_ref() != Some(&id) {
            self.aoe.session_reset();
        }
        if let Ok(replay) = self.identity.finish(Some(id)) {
            for admitted in replay {
                self.delivered(self.aoe.ingest(admitted, false, 0, 0));
            }
        }
        self.aoe.set_loading_history(false);
        self.revision = self.aoe.leases.wakeup_revision();
    }

    pub(crate) async fn update(
        &mut self,
        params: &serde_json::Value,
        now_ms: i64,
    ) -> Option<WakeupLeaseSnapshot> {
        let mut notification: SessionNotification = serde_json::from_value(params.clone()).ok()?;
        // Only routing and primitive metadata survive a held anchor, never message bodies.
        if !matches!(notification.update, SessionUpdate::SubagentUpdate(_)) {
            let mut update = ToolCallUpdate::new("", Default::default());
            update.meta = aoe_meta::session_update_of(params)
                .and_then(|update| update.get("_meta"))
                .and_then(serde_json::Value::as_object)
                .cloned();
            notification.update = SessionUpdate::ToolCallUpdate(update);
        }
        // Derived lapse reporting belongs to the daemon, not this classifier.
        self.aoe.leases.drain_expired(now_ms);
        let admitted = self.identity.notification(notification, None).await.ok()?;
        let skipped = self.identity.take_discarded_adapter_frames();
        self.delivered(self.aoe.skip_frames(skipped, now_ms));
        if let Some((admitted, _guard)) = admitted {
            self.delivered(self.aoe.ingest(admitted, true, 0, now_ms));
        }
        let revision = self.aoe.leases.wakeup_revision();
        if revision == self.revision {
            return None;
        }
        self.revision = revision;
        Some(WakeupLeaseSnapshot {
            session_id: self.identity.current()?.0.to_string(),
            ids: self.aoe.leases.wakeup_ids(),
        })
    }

    fn delivered(&self, ingested: Ingested) {
        let frames = match ingested {
            Ingested::Deliver(frames) | Ingested::DeliverThenLost(frames, _, _) => frames,
            Ingested::Lost(_, _) => return,
        };
        for frame in frames {
            if let SessionUpdate::SubagentUpdate(update) = &frame.admitted.notification.update {
                self.identity
                    .mark_delivered(&frame.admitted.notification.session_id, update);
            }
        }
    }
}
