//! Follows a Claude `Workflow` run's `journal.jsonl`, which lists each agent
//! the run starts (`started`) and the result it returns (`result`).
//!
//! The journal, not the agent's transcript, ends a workflow agent: an agent
//! asked for structured output finishes on a tool call and never writes the
//! `end_turn` the sub-agent tailer completes on. Each agent's transcript is
//! still followed for progress (`spawn_progress_tailer`).

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::acp::event_sender::WeakEventSender;
use crate::time::Timestamp;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::acp::background_agent::{preview, spawn_progress_tailer, ActiveAgents};
use crate::acp::state::{
    BackgroundAgentStatus, Event, WorkflowAgents, WorkflowLaunch, WorkflowRef,
};
use crate::acp::task_transcript::{
    TaskReadOwner, FALLBACK_POLL, MAX_LINE_BYTES, READ_CHUNK_BYTES, SAFETY_REREAD, WATCH_DEBOUNCE,
};
use crate::file_watch::{FileMatcher, FileWatchService, WatchSpec};
use crate::process::worker_registry::RegistryBusy;

async fn blocking_with_retry<T, F>(
    owner: &TaskReadOwner,
    #[cfg(debug_assertions)] agents: &ActiveAgents,
    effect: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let mut pending = Some(effect);
    loop {
        let access = owner.clone();
        let (remaining, result) = tokio::task::spawn_blocking(move || {
            let result = access.effect(|| pending.take().expect("pending journal effect")());
            (pending, result)
        })
        .await?;
        match remaining {
            // Only retry failed admission, never an effect that already ran.
            Some(effect)
                if result
                    .as_ref()
                    .is_err_and(|error| error.is::<RegistryBusy>()) =>
            {
                #[cfg(debug_assertions)]
                if let Some(observed) = agents.test_journal_registry_busy.lock().unwrap().take() {
                    let _ = observed.send(());
                }
                owner.with_owner(|| Ok(()))?;
                pending = Some(effect);
                tokio::time::sleep(FALLBACK_POLL).await;
            }
            _ => return result,
        }
    }
}

pub struct WorkflowJournal {
    pub launch: WorkflowLaunch,
    /// The `Workflow` tool call, which every agent of the run links to.
    pub tool_call_id: String,
    pub claude_home: PathBuf,
    pub known: WorkflowAgents,
    pub event_tx: WeakEventSender,
    pub bg_agents: Arc<ActiveAgents>,
    pub watch: Arc<FileWatchService>,
}

enum Dir {
    Ready(PathBuf),
    NotYet,
    Rejected,
}

impl WorkflowJournal {
    /// Follows the journal until `ended` fires (the run is over: what is left
    /// is read, then agents that never reported are detached) or `stopped`
    /// does (another launch took over the task).
    pub(crate) async fn run(
        mut self,
        ended: CancellationToken,
        stopped: CancellationToken,
        owner: TaskReadOwner,
    ) {
        let home = Arc::new(self.claude_home.clone());
        let requested: Arc<str> = self.launch.transcript_dir.as_str().into();
        let dir = loop {
            let home = Arc::clone(&home);
            let requested = Arc::clone(&requested);
            let resolved = blocking_with_retry(
                &owner,
                #[cfg(debug_assertions)]
                &self.bg_agents,
                move || Ok(resolve_dir(&home, &requested)),
            )
            .await;
            match resolved {
                Err(_) => return,
                Ok(dir) => match dir {
                    Dir::Ready(dir) => break dir,
                    Dir::Rejected => {
                        warn!(
                            target: "acp.protocol",
                            run_id = %self.launch.run_id,
                            "workflow transcript directory is outside the Claude home; not following its agents"
                        );
                        return self.settle_without_journal(ended, stopped, owner).await;
                    }
                    Dir::NotYet => tokio::select! {
                        biased;
                        () = stopped.cancelled() => return,
                        () = ended.cancelled() => return self.settle_without_journal(ended, stopped, owner).await,
                        () = tokio::time::sleep(FALLBACK_POLL) => {}
                    },
                },
            }
        };
        if owner.authority().bind_workflow_root(&dir).is_err() {
            return;
        }
        let journal = Arc::new(dir.join("journal.jsonl"));
        let watch = Arc::clone(&self.watch);
        let watch_dir = dir.clone();
        let watch_journal = Arc::clone(&journal);
        let subscription = blocking_with_retry(
            &owner,
            #[cfg(debug_assertions)]
            &self.bg_agents,
            move || {
                Ok(watch.subscribe_channel(
                    WatchSpec {
                        dir: watch_dir,
                        matcher: FileMatcher::Exact(watch_journal.as_ref().clone()),
                        debounce: Some(WATCH_DEBOUNCE),
                    },
                    16,
                ))
            },
        )
        .await;
        let Ok(subscription) = subscription else {
            return;
        };
        let (mut changes, _subscription) = match subscription {
            Ok((changes, subscription)) => (changes, Some(subscription)),
            Err(_) => (tokio::sync::mpsc::channel(1).1, None),
        };
        let launched = std::mem::take(&mut self.known.launched);
        let completed = std::mem::take(&mut self.known.completed);
        let mut follower = Follower {
            launched,
            completed,
            journal: self,
            dir,
            owner,
            offset: 0,
            carry: Vec::new(),
            skipping_line: false,
            tailers: HashMap::new(),
        };
        let mut watched = true;
        loop {
            if follower.journal.event_tx.upgrade().is_none() || !follower.read_new(&journal).await {
                follower.stop_tailers();
                return;
            }
            tokio::select! {
                biased;
                () = stopped.cancelled() => {
                    follower.stop_tailers();
                    return;
                }
                () = ended.cancelled() => {
                    if follower.read_new(&journal).await {
                        follower.detach_unreported().await;
                    }
                    follower.stop_tailers();
                    return;
                }
                change = changes.recv(), if watched => watched = change.is_some(),
                () = tokio::time::sleep(if watched { SAFETY_REREAD } else { FALLBACK_POLL }) => {}
            }
        }
    }
}

impl WorkflowJournal {
    /// With no journal to read, the agents the log recorded as launched (a
    /// resumed run) are still settled when the run ends.
    async fn settle_without_journal(
        self,
        ended: CancellationToken,
        stopped: CancellationToken,
        owner: TaskReadOwner,
    ) {
        tokio::select! {
            biased;
            () = stopped.cancelled() => return,
            () = ended.cancelled() => {}
        }
        let mut unreported: Vec<&String> = self
            .known
            .launched
            .difference(&self.known.completed)
            .collect();
        unreported.sort();
        for agent_id in unreported {
            let witness = self.known.resources.get(agent_id).map(Arc::as_ref);
            if !owner
                .publish_resource(&self.event_tx, detached(agent_id), witness)
                .await
            {
                return;
            }
        }
    }
}

fn resolve_dir(claude_home: &Path, transcript_dir: &str) -> Dir {
    if transcript_dir.is_empty() {
        return Dir::Rejected;
    }
    let Ok(home) = std::fs::canonicalize(claude_home) else {
        return Dir::Rejected;
    };
    match std::fs::canonicalize(transcript_dir) {
        Ok(dir) if dir.starts_with(&home) && dir != home => Dir::Ready(dir),
        Ok(_) => Dir::Rejected,
        Err(e) if e.kind() == ErrorKind::NotFound => Dir::NotYet,
        Err(_) => Dir::Rejected,
    }
}

/// Agent ids name transcript files, so only plain ids are accepted.
fn valid_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What a `result` entry says, short enough for the panel.
fn result_text(result: &serde_json::Value) -> Option<String> {
    let text = match result {
        serde_json::Value::Null => return None,
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(o) => match ["summary", "title"]
            .iter()
            .find_map(|key| o.get(*key).and_then(|v| v.as_str()))
        {
            Some(s) => s.to_string(),
            None => result.to_string(),
        },
        other => other.to_string(),
    };
    Some(preview(&text)).filter(|t| !t.is_empty())
}

struct Follower {
    journal: WorkflowJournal,
    dir: PathBuf,
    owner: TaskReadOwner,
    offset: u64,
    carry: Vec<u8>,
    /// Inside a line too long to buffer.
    skipping_line: bool,
    launched: HashSet<String>,
    completed: HashSet<String>,
    tailers: HashMap<String, (CancellationToken, Option<tokio::task::JoinHandle<()>>)>,
}

impl Follower {
    /// Handles every complete line appended since the last read. False once
    /// the session's event channel is gone.
    async fn read_new(&mut self, journal: &Arc<PathBuf>) -> bool {
        let path = Arc::clone(journal);
        let offset = self.offset;
        let opened = blocking_with_retry(
            &self.owner,
            #[cfg(debug_assertions)]
            &self.journal.bg_agents,
            move || {
                let Ok(mut file) = std::fs::File::open(path.as_ref()) else {
                    return Ok(None);
                };
                let len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
                let start = if len < offset { 0 } else { offset };
                if file.seek(SeekFrom::Start(start)).is_err() {
                    return Ok(None);
                }
                Ok(Some((file, len, start)))
            },
        )
        .await;
        let (mut file, len, start) = match opened {
            Ok(Some(opened)) => opened,
            Ok(None) => return true,
            Err(_) => return false,
        };
        if len < self.offset {
            self.carry.clear();
            self.skipping_line = false;
        }
        self.offset = start;
        let mut chunk = vec![0; READ_CHUNK_BYTES];
        loop {
            let read = blocking_with_retry(
                &self.owner,
                #[cfg(debug_assertions)]
                &self.journal.bg_agents,
                move || {
                    let read = file.read(&mut chunk);
                    Ok((file, chunk, read))
                },
            )
            .await;
            let (returned_file, returned_chunk, read) = match read {
                Ok(read) => read,
                Err(_) => return false,
            };
            file = returned_file;
            chunk = returned_chunk;
            let n = match read {
                Ok(0) | Err(_) => return true,
                Ok(n) => n,
            };
            self.offset += n as u64;
            for line in Self::split_lines(&mut self.carry, &mut self.skipping_line, &chunk[..n]) {
                if !self.handle_line(&line).await {
                    return false;
                }
            }
            #[cfg(debug_assertions)]
            crate::acp::background_agent::wait_for_test_phase(
                &self.journal.bg_agents.test_journal_chunk,
            )
            .await;
        }
    }

    fn split_lines(carry: &mut Vec<u8>, skipping_line: &mut bool, mut rest: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            if *skipping_line {
                *skipping_line = false;
            } else if carry.len() + end <= MAX_LINE_BYTES {
                carry.extend_from_slice(&rest[..end]);
                lines.push(std::mem::take(carry));
            }
            carry.clear();
            rest = &rest[end + 1..];
        }
        if !*skipping_line {
            if carry.len() + rest.len() > MAX_LINE_BYTES {
                carry.clear();
                *skipping_line = true;
            } else {
                carry.extend_from_slice(rest);
            }
        }
        lines
    }

    async fn handle_line(&mut self, line: &[u8]) -> bool {
        let Ok(entry) = serde_json::from_slice::<serde_json::Value>(line) else {
            return true;
        };
        let str_field = |key: &str| entry.get(key).and_then(|v| v.as_str());
        let Some(agent_id) = str_field("agentId").filter(|id| valid_agent_id(id)) else {
            return true;
        };
        match str_field("type") {
            Some("started") => {
                let output_file = self.dir.join(format!("agent-{agent_id}.jsonl"));
                let launch_event = if self.launched.insert(agent_id.to_string()) {
                    Some(Event::BackgroundAgentLaunched {
                        agent_id: agent_id.to_string(),
                        tool_call_id: self.journal.tool_call_id.clone(),
                        description: str_field("label").unwrap_or("workflow agent").to_string(),
                        prompt: String::new(),
                        model: String::new(),
                        output_file: output_file.to_string_lossy().into_owned(),
                        workflow: Some(WorkflowRef {
                            run_id: self.journal.launch.run_id.clone(),
                            name: self.journal.launch.name.clone(),
                            phase: str_field("phase").unwrap_or_default().to_string(),
                        }),
                        started_at: Timestamp::now(),
                    })
                } else {
                    None
                };
                if !self.completed.contains(agent_id) && !self.tailers.contains_key(agent_id) {
                    let stop = CancellationToken::new();
                    let retained = self.journal.known.resources.get(agent_id).cloned();
                    let authority = match self.owner.authority().workflow_child(
                        agent_id,
                        &output_file,
                        retained,
                    ) {
                        Ok(authority) => authority,
                        Err(_) => {
                            return launch_event.is_none() || self.send(launch_event.unwrap()).await
                        }
                    };
                    let tailer = spawn_progress_tailer(
                        (
                            agent_id.to_string(),
                            output_file.to_string_lossy().into_owned(),
                        ),
                        self.journal.event_tx.clone(),
                        self.journal.bg_agents.clone(),
                        stop.clone(),
                        authority,
                        launch_event,
                        self.owner.clone(),
                    )
                    .await;
                    let tailer = tailer.map(|(task, witness)| {
                        self.journal
                            .known
                            .resources
                            .insert(agent_id.to_string(), witness);
                        task
                    });
                    self.tailers.insert(agent_id.to_string(), (stop, tailer));
                } else if let Some(event) = launch_event {
                    return self.send(event).await;
                }
                true
            }
            Some("result") => {
                if !self.completed.insert(agent_id.to_string()) {
                    return true;
                }
                self.finish_tailer(agent_id).await;
                let result = entry.get("result").and_then(result_text);
                self.send(completed(
                    agent_id,
                    BackgroundAgentStatus::Completed,
                    result,
                    None,
                ))
                .await
            }
            _ => true,
        }
    }

    async fn detach_unreported(&mut self) {
        let mut unreported: Vec<String> =
            self.launched.difference(&self.completed).cloned().collect();
        unreported.sort();
        for agent_id in unreported {
            self.finish_tailer(&agent_id).await;
            let event = detached(&agent_id);
            self.completed.insert(agent_id);
            if !self.send(event).await {
                return;
            }
        }
    }

    /// Stops an agent's tailer and waits for its final progress, which then
    /// precedes the completion.
    async fn finish_tailer(&mut self, agent_id: &str) {
        if let Some((stop, tailer)) = self.tailers.remove(agent_id) {
            stop.cancel();
            if let Some(tailer) = tailer {
                let _ = tailer.await;
            }
        }
    }

    fn stop_tailers(&mut self) {
        for (stop, _) in self.tailers.values() {
            stop.cancel();
        }
        self.tailers.clear();
    }

    async fn send(&self, event: Event) -> bool {
        let witness = match &event {
            Event::BackgroundAgentProgress { agent_id, .. }
            | Event::BackgroundAgentCompleted { agent_id, .. } => {
                self.journal.known.resources.get(agent_id).map(Arc::as_ref)
            }
            _ => None,
        };
        self.owner
            .publish_resource(&self.journal.event_tx, event, witness)
            .await
    }
}

fn detached(agent_id: &str) -> Event {
    completed(
        agent_id,
        BackgroundAgentStatus::Detached,
        None,
        Some("workflow ended before this agent reported".into()),
    )
}

fn completed(
    agent_id: &str,
    status: BackgroundAgentStatus,
    result: Option<String>,
    warning: Option<String>,
) -> Event {
    Event::BackgroundAgentCompleted {
        agent_id: agent_id.to_string(),
        status,
        tools: Vec::new(),
        result,
        warning,
        ended_at: Timestamp::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lines_split_across_reads_are_joined() {
        let mut carry = Vec::new();
        let mut skipping_line = false;
        assert!(Follower::split_lines(&mut carry, &mut skipping_line, b"{\"a\":").is_empty());
        assert_eq!(
            Follower::split_lines(&mut carry, &mut skipping_line, b"1}\n{\"b\":2}\n{\"c"),
            [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]
        );
        assert_eq!(carry, b"{\"c");
    }

    #[test]
    fn result_text_prefers_a_summary() {
        for (result, expect) in [
            (serde_json::json!({"summary": "s", "title": "t"}), Some("s")),
            (serde_json::json!({"title": "t", "fixes": []}), Some("t")),
            (serde_json::json!("plain"), Some("plain")),
            (serde_json::json!({"n": 1}), Some(r#"{"n":1}"#)),
            (serde_json::Value::Null, None),
            (serde_json::json!(""), None),
        ] {
            assert_eq!(result_text(&result).as_deref(), expect, "{result}");
        }
    }
}
