//! What a worker's MCP set was at launch, so a later change can restart it.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::acp::establishment::{
    AttemptId, AuthorityKey, EstablishmentAttempt, EstablishmentTarget, NativeEstablishmentReceipt,
};
use crate::acp::runner_lifecycle::RunnerIdentity;
use crate::acp::state::NativeEventContext;

/// The launch facts a re-resolution needs beyond the session row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpStamp {
    pub agent_key: String,
    pub adapter: String,
    pub profile: Option<String>,
    pub cwd: PathBuf,
    pub config_path: PathBuf,
    pub native_config_override: Option<PathBuf>,
    /// Only `CLAUDE_CONFIG_DIR` of the launch environment; the rest may hold secrets.
    pub env_config_dir: Option<String>,
    /// `HOME` of the launch environment, where native servers were read.
    #[serde(default)]
    pub env_home: Option<String>,
    /// Launch variables the configured environment does not give, such as hook output. A probe
    /// cannot know their values, so the fingerprint keeps their references unexpanded.
    #[serde(default)]
    pub opaque_env_names: std::collections::BTreeSet<String>,
    /// Such variables that were empty, which a probe can reproduce.
    #[serde(default)]
    pub empty_env_names: std::collections::BTreeSet<String>,
    pub fingerprint: Fingerprint,
    /// Native config entries already malformed at launch.
    #[serde(default)]
    pub skipped: std::collections::BTreeSet<String>,
}

/// A digest per transport, since an agent drops the transports it does not accept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub stdio: String,
    pub http: String,
    pub sse: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReloadHold {
    pub source: RunnerIdentity,
    pub context: NativeEventContext,
    pub applied: AuthorityKey,
    pub native_sid: String,
}

impl ReloadHold {
    pub(crate) fn accepts(&self, attempt: &EstablishmentAttempt) -> bool {
        attempt.source_context == self.context
            && attempt.preimage.authority == Some(self.applied)
            && matches!(&attempt.target, EstablishmentTarget::Load { session_id, import: false }
                if session_id == &self.native_sid)
    }
}

pub(crate) enum ReloadMark {
    Unbound,
    Bound(ReloadHold),
}

#[derive(Serialize, Deserialize)]
struct ReloadCandidate<T> {
    source: ReloadHold,
    attempt: AttemptId,
    producer: uuid::Uuid,
    stamp: T,
}

impl McpStamp {
    pub fn load(session_id: &str) -> Option<Self> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id).ok()?;
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// So an earlier worker's stamp never stands for the new one.
    pub fn discard(session_id: &str) {
        if let Err(error) =
            crate::process::worker_registry::mcp_stamp_path(session_id).and_then(remove)
        {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping an outdated MCP stamp");
        }
    }

    pub fn forget(session_id: &str) -> Result<()> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        for kind in [NOTICED, NEXT, TRANSPORTS] {
            remove(path.with_extension(kind))?;
        }
        remove(Self::reload_path(session_id)?)?;
        remove(path)
    }

    /// The remote transports the worker's agent accepts, known once it has answered `initialize`.
    pub fn note_transports(session_id: &str, http: bool, sse: bool) {
        Self::mark(session_id, TRANSPORTS, &format!("{http} {sse}"));
    }

    /// `(http, sse)`; both until the agent has said otherwise.
    pub fn transports(session_id: &str) -> (bool, bool) {
        let accepts = |http, sse| Self::marked(session_id, TRANSPORTS, &format!("{http} {sse}"));
        [(true, false), (false, true), (false, false)]
            .into_iter()
            .find(|&(http, sse)| accepts(http, sse))
            .unwrap_or((true, true))
    }

    /// The change a worker that cannot reload was already told about. Kept apart from the
    /// stamp, which stays what the worker launched with.
    pub fn note_noticed(session_id: &str, change: &str) {
        Self::mark(session_id, NOTICED, change);
    }

    pub fn noticed(session_id: &str, change: &str) -> bool {
        Self::marked(session_id, NOTICED, change)
    }

    fn mark(session_id: &str, kind: &str, value: &str) {
        let written =
            crate::process::worker_registry::mcp_stamp_path(session_id).and_then(|path| {
                crate::session::atomic_write(&path.with_extension(kind), value.as_bytes())
                    .context("writing an MCP mark")
            });
        if let Err(error) = written {
            tracing::warn!(target: "acp.mcp", session = %session_id, kind, %error, "keeping an MCP mark failed");
        }
    }

    fn marked(session_id: &str, kind: &str, value: &str) -> bool {
        crate::process::worker_registry::mcp_stamp_path(session_id)
            .ok()
            .and_then(|path| std::fs::read_to_string(path.with_extension(kind)).ok())
            .is_some_and(|stored| stored == value)
    }

    /// A hold identifies which stopped worker and saved conversation a reload may replace.
    pub(crate) fn hold_reload(session_id: &str, hold: &ReloadHold) -> Result<()> {
        crate::session::atomic_write(&Self::reload_path(session_id)?, &serde_json::to_vec(hold)?)
            .context("marking the MCP reload")
    }

    pub(crate) fn read_reload(session_id: &str) -> Result<Option<ReloadMark>> {
        match std::fs::read(Self::reload_path(session_id)?) {
            Ok(raw) => Ok(Some(match serde_json::from_slice(&raw) {
                Ok(hold) => ReloadMark::Bound(hold),
                Err(_) => ReloadMark::Unbound,
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("reading the MCP reload mark"),
        }
    }

    pub(crate) fn held_reload(session_id: &str) -> Option<ReloadHold> {
        match Self::read_reload(session_id).ok().flatten()? {
            ReloadMark::Unbound => None,
            ReloadMark::Bound(hold) => Some(hold),
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn hold_for_test(session_id: &str) -> Result<()> {
        crate::session::atomic_write(&Self::reload_path(session_id)?, b"")
    }

    pub fn reload_held(session_id: &str) -> bool {
        Self::reload_path(session_id).is_ok_and(|path| path.exists())
    }

    pub(crate) fn establish_reload(session_id: &str, receipt: &NativeEstablishmentReceipt) {
        let Some(hold) = Self::held_reload(session_id) else {
            return;
        };
        if receipt.owner == hold.source
            || receipt.session_id() != Some(hold.native_sid.as_str())
            || !hold.accepts(&receipt.attempt)
        {
            return;
        }
        let promote = || -> Result<bool> {
            let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
            let staged = match std::fs::read(path.with_extension(NEXT)) {
                Ok(staged) => staged,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let candidate: ReloadCandidate<McpStamp> = serde_json::from_slice(&staged)?;
            if candidate.source != hold
                || candidate.attempt != receipt.attempt.id
                || Some(candidate.producer) != receipt.attempt.producer
            {
                return Ok(false);
            }
            candidate.stamp.write(&path)?;
            Ok(true)
        };
        match promote() {
            Ok(true) => Self::release_reload(session_id),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping the earlier MCP stamp");
            }
        }
    }

    /// Ends the hold without adopting what an unestablished replacement launched with.
    pub fn release_reload(session_id: &str) {
        let released = Self::reload_path(session_id).and_then(|path| {
            remove(path.clone())?;
            remove(path.with_extension(NEXT))
        });
        if let Err(error) = released {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "cleaning up the MCP reload mark");
        }
    }

    pub(crate) fn discard_reload(session_id: &str) -> Result<()> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        remove(path.with_extension(NEXT))?;
        remove(path.with_extension("reload"))
    }

    fn reload_path(session_id: &str) -> Result<PathBuf> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        Ok(path.with_extension("reload"))
    }

    pub(crate) fn stage_reload(
        &self,
        session_id: &str,
        hold: ReloadHold,
        attempt: &EstablishmentAttempt,
    ) -> Result<()> {
        anyhow::ensure!(
            hold.accepts(attempt),
            "The agent could not restart with the changed MCP servers. The saved conversation was not replaced. Restart the session to try again."
        );
        let candidate = ReloadCandidate {
            source: hold,
            attempt: attempt.id,
            producer: attempt
                .producer
                .context("MCP reload has no bound producer")?,
            stamp: self,
        };
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        crate::session::atomic_write(&path.with_extension(NEXT), &serde_json::to_vec(&candidate)?)
            .context("staging the MCP baseline for the replacement")
    }

    pub fn commit(&self, session_id: &str) {
        if let Err(error) = self.save(session_id) {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "MCP changes will not restart this session");
            Self::discard(session_id);
        }
    }

    pub fn save(&self, session_id: &str) -> Result<()> {
        self.write(&crate::process::worker_registry::mcp_stamp_path(
            session_id,
        )?)
    }

    fn write(&self, path: &std::path::Path) -> Result<()> {
        crate::session::atomic_write(path, &serde_json::to_vec(self)?)
            .context("writing the MCP stamp")
    }
}

#[cfg(test)]
pub(crate) fn test_reload(
    id: &str,
) -> (ReloadHold, EstablishmentAttempt, crate::session::Instance) {
    use crate::acp::establishment::{AcpEstablishment, AuthorityPhase};
    let storage = crate::session::Storage::new_unwatched("default").unwrap();
    let mut row = crate::session::Instance::new("stamp", "/tmp");
    row.id = id.to_owned();
    row.runtime = crate::session::View::Structured;
    row.status = crate::session::Status::Starting;
    row.acp_session_id = Some("native".into());
    let applied = AuthorityKey {
        id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        phase: AuthorityPhase::Applied,
    };
    row.acp_establishment = Some(AcpEstablishment::Applied {
        attempt_id: applied.id,
    });
    let initial = row.arm_acp_establishment(&storage, None).unwrap();
    let attempt = row
        .bind_acp_producer(&storage, &initial, uuid::Uuid::new_v4())
        .unwrap();
    let hold = ReloadHold {
        source: RunnerIdentity::unattested(11, 1),
        context: attempt.source_context,
        applied,
        native_sid: "native".into(),
    };
    (hold, attempt, row)
}

const NOTICED: &str = "noticed";
const NEXT: &str = "next";
const TRANSPORTS: &str = "transports";

fn remove(path: PathBuf) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).context("removing an MCP stamp file")
        }
        _ => Ok(()),
    }
}

/// Over the servers a launch forwards, each with what else decides how the agent gets it.
pub fn fingerprint(servers: impl Iterator<Item = impl Serialize>) -> String {
    let bytes = serde_json::to_vec(&servers.collect::<Vec<_>>()).unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::mcp_rewrite::test_support::{RecordingRewriter, SlotGuard};
    use crate::acp::supervisor::probe_mcp;
    use crate::session::test_support::isolate_app_dir;
    use std::path::Path;

    #[test]
    #[serial_test::serial]
    fn a_reload_replacement_becomes_the_baseline_only_once_established() {
        let _app = isolate_app_dir();
        let stamp = |fingerprint: &str| McpStamp {
            fingerprint: Fingerprint {
                stdio: fingerprint.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let stored = || McpStamp::load("s").unwrap().fingerprint.stdio;
        use crate::acp::establishment::{NativeEstablishmentOutcome, NativeReplayClosure};
        let (hold, attempt, _) = test_reload("s");
        stamp("approved").save("s").unwrap();
        McpStamp::hold_reload("s", &hold).unwrap();
        let mut foreign = attempt.clone();
        foreign.target = EstablishmentTarget::Load {
            session_id: "other".into(),
            import: false,
        };
        assert!(stamp("other")
            .stage_reload("s", hold.clone(), &foreign)
            .is_err());
        stamp("replacement")
            .stage_reload("s", hold.clone(), &attempt)
            .unwrap();
        let mut receipt = NativeEstablishmentReceipt {
            attempt: std::sync::Arc::new(attempt),
            owner: hold.source,
            store: None,
            transcript_shared_with_cli: None,
            outcome: NativeEstablishmentOutcome::Succeeded {
                session_id: hold.native_sid,
            },
            replay: NativeReplayClosure {
                notifications: 0,
                closed: true,
                lost: false,
            },
        };
        McpStamp::establish_reload("s", &receipt);
        assert!(McpStamp::reload_held("s"));
        assert_eq!(stored(), "approved");
        receipt.owner = RunnerIdentity::unattested(12, 2);
        let mut wrong_producer = receipt.clone();
        std::sync::Arc::make_mut(&mut wrong_producer.attempt).producer = Some(uuid::Uuid::new_v4());
        McpStamp::establish_reload("s", &wrong_producer);
        assert!(McpStamp::reload_held("s"));
        assert_eq!(stored(), "approved");
        McpStamp::establish_reload("s", &receipt);
        assert!(!McpStamp::reload_held("s"));
        assert_eq!(stored(), "replacement");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_fingerprint_follows_the_forwarded_servers() {
        let _app = isolate_app_dir();
        let dir = crate::session::get_app_dir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let write = |path: &Path, command: &str| {
            std::fs::write(
                path,
                format!(r#"{{"mcpServers":{{"docs":{{"command":"{command}"}}}}}}"#),
            )
            .unwrap();
        };
        write(&dir.join("mcp.json"), "one");
        let inputs = McpStamp {
            agent_key: "claude".into(),
            adapter: "claude".into(),
            cwd: project.path().into(),
            config_path: project.path().into(),
            native_config_override: Some(store.path().into()),
            ..Default::default()
        };
        let probe =
            |stamp: McpStamp| async move { probe_mcp("s", &stamp, None, None).await.unwrap().0 };
        let launched = probe(inputs).await;
        assert_eq!(probe(launched.clone()).await, launched);

        std::fs::write(dir.join("config.toml"), "[mcp.toggles]\nother = false\n").unwrap();
        assert_eq!(
            probe(launched.clone()).await,
            launched,
            "a switch that reaches nothing"
        );
        let tool_off = "[mcp.tool_toggles.servers.docs.tools]\nsearch = false\n";
        std::fs::write(dir.join("config.toml"), tool_off).unwrap();
        assert_ne!(probe(launched.clone()).await, launched, "a tool switch");
        std::fs::remove_file(dir.join("config.toml")).unwrap();

        write(&dir.join("mcp.json"), "two");
        let edited = probe(launched.clone()).await;
        assert_ne!(edited, launched, "an edited server");

        std::fs::remove_file(dir.join("mcp.json")).unwrap();
        write(&store.path().join(".claude.json"), "native");
        assert_ne!(
            probe(edited.clone()).await,
            edited,
            "the launch's own native store"
        );

        let native = probe(edited).await;
        let remote = r#"{"mcpServers":{"web":{"type":"http","url":"https://docs.example"}}}"#;
        std::fs::write(dir.join("mcp.json"), remote).unwrap();
        McpStamp::note_transports("s", false, false);
        assert_eq!(
            probe(native.clone()).await,
            native,
            "the agent never gets it"
        );
        let tool_off = "[mcp.tool_toggles.servers.web.tools]\nsearch = false\n";
        std::fs::write(dir.join("config.toml"), tool_off).unwrap();
        assert_ne!(
            probe(native.clone()).await,
            native,
            "a filtered http server reaches the agent as a command"
        );
        std::fs::remove_file(dir.join("config.toml")).unwrap();
        McpStamp::note_transports("s", true, false);
        assert_ne!(probe(native.clone()).await, native);
        std::fs::remove_file(dir.join("mcp.json")).unwrap();
        let office = tempfile::tempdir().unwrap();
        std::fs::create_dir(office.path().join(".gemini")).unwrap();
        write(&office.path().join(".gemini/settings.json"), "office");
        let gemini = |home: Option<&Path>| McpStamp {
            agent_key: "gemini".into(),
            adapter: "gemini".into(),
            env_home: home.map(|home| home.display().to_string()),
            ..native.clone()
        };
        assert_ne!(
            probe(gemini(Some(office.path()))).await.fingerprint,
            probe(gemini(None)).await.fingerprint,
            "native servers follow the launch's HOME"
        );
        let _rewriter = SlotGuard::install(RecordingRewriter::returning(Vec::new()));
        assert_ne!(
            probe(native.clone()).await,
            native,
            "a plugin's editing step"
        );
    }
}
