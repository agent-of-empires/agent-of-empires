//! Provider-ledger calls run off the async executor and outside supervisor locks.

use std::sync::Arc;

use tokio::sync::broadcast;

use super::{sequence_slot, BroadcastSink, Supervisor};
use crate::acp::provider_switch::{
    ProviderSwitchCommand, ProviderSwitchOutcome, ProviderSwitchRecordV1,
};

impl<S: BroadcastSink> Supervisor<S> {
    pub async fn provider_switch_command(
        &self,
        command: ProviderSwitchCommand,
    ) -> anyhow::Result<Option<ProviderSwitchOutcome>> {
        let session_id = match &command {
            ProviderSwitchCommand::Admit(admission) => &admission.session_id,
            ProviderSwitchCommand::Bind { fence }
            | ProviderSwitchCommand::Commit { fence, .. }
            | ProviderSwitchCommand::Candidate { fence, .. }
            | ProviderSwitchCommand::InvalidateCandidate { fence, .. }
            | ProviderSwitchCommand::Interrupt { fence, .. }
            | ProviderSwitchCommand::Supersede { fence, .. }
            | ProviderSwitchCommand::RefusePrompt { fence, .. } => &fence.session_id,
            ProviderSwitchCommand::Fail { session_id, .. }
            | ProviderSwitchCommand::Refuse { session_id, .. }
            | ProviderSwitchCommand::Recover { session_id, .. } => session_id,
        }
        .clone();
        // Capture the counter before releasing control to a blocking task: a purge
        // that retires it must also refuse this command, even when it runs later.
        let life = sequence_slot(&self.next_seqs, &session_id).life;
        let sink = Arc::clone(&self.sink);
        tokio::task::spawn_blocking(move || {
            sink.provider_switch_command(&session_id, life, command)
                .wait()
        })
        .await?
    }

    pub async fn provider_switch_lookup(
        &self,
        session_id: &str,
        switch_id: &str,
        provider: &str,
    ) -> anyhow::Result<Option<ProviderSwitchRecordV1>> {
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        let switch_id = switch_id.to_owned();
        let provider = provider.to_owned();
        tokio::task::spawn_blocking(move || {
            sink.provider_switch_lookup(&session_id, &switch_id, &provider)
        })
        .await?
    }

    pub async fn provider_switch_record(
        &self,
        session_id: &str,
        switch_id: &str,
    ) -> anyhow::Result<Option<ProviderSwitchRecordV1>> {
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        let switch_id = switch_id.to_owned();
        tokio::task::spawn_blocking(move || sink.provider_switch_record(&session_id, &switch_id))
            .await?
    }

    pub async fn provider_switch_outcome(
        &self,
        session_id: &str,
        switch_id: &str,
    ) -> anyhow::Result<Option<ProviderSwitchOutcome>> {
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        let switch_id = switch_id.to_owned();
        tokio::task::spawn_blocking(move || sink.provider_switch_outcome(&session_id, &switch_id))
            .await?
    }

    pub async fn latest_provider_switch_outcome(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<ProviderSwitchOutcome>> {
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || sink.latest_provider_switch_outcome(&session_id))
            .await?
    }

    pub async fn provider_switch_records(&self) -> anyhow::Result<Vec<ProviderSwitchRecordV1>> {
        let sink = Arc::clone(&self.sink);
        tokio::task::spawn_blocking(move || sink.provider_switch_records()).await?
    }

    pub fn subscribe_provider_switches(
        &self,
    ) -> Option<broadcast::Receiver<ProviderSwitchOutcome>> {
        self.sink.subscribe_provider_switches()
    }

    /// Session ids whose provider outcome projection must be read again after deletion.
    pub fn subscribe_provider_switch_invalidations(&self) -> Option<broadcast::Receiver<String>> {
        self.sink.subscribe_provider_switch_invalidations()
    }
}
