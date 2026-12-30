//! What a worker's MCP set was at launch, so a later change can restart it.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::session::mcp::mcp_auth::McpAuthKeyId;
use crate::session::mcp::project_mcp::ProjectMcpServer;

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
        for kind in [STARTED_EMPTY, NOTICED, NEXT, TRANSPORTS] {
            remove(path.with_extension(kind))?;
        }
        remove(Self::reload_path(session_id)?)?;
        remove(path)
    }

    /// The conversation AoE created with `session/new`. One without this mark may hold history
    /// no prompt in the session's log shows.
    pub fn note_started_empty(session_id: &str, acp_session_id: &str) {
        Self::mark(session_id, STARTED_EMPTY, acp_session_id);
    }

    pub fn started_empty(session_id: &str, acp_session_id: &str) -> bool {
        Self::marked(session_id, STARTED_EMPTY, acp_session_id)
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

    /// Until a conversation is assigned again, a launch must load the stored one rather
    /// than start over. Persisted, so a daemon restart does not lift it.
    pub fn hold_reload(session_id: &str, keep_conversation: bool) -> Result<()> {
        let value = if keep_conversation {
            KEEP_CONVERSATION
        } else {
            ""
        };
        crate::session::atomic_write(&Self::reload_path(session_id)?, value.as_bytes())
            .context("marking the MCP reload")
    }

    pub fn reload_held(session_id: &str) -> bool {
        Self::reload_path(session_id).is_ok_and(|path| path.exists())
    }

    pub fn conversation_held(session_id: &str) -> bool {
        Self::reload_path(session_id)
            .ok()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .is_some_and(|value| value == KEEP_CONVERSATION)
    }

    /// The replacement has its conversation, so what it launched with is the new baseline.
    pub fn establish_reload(session_id: &str) {
        let promoted =
            crate::process::worker_registry::mcp_stamp_path(session_id).and_then(|path| {
                match std::fs::rename(path.with_extension(NEXT), &path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        Err(error).context("keeping the MCP stamp of the replacement")
                    }
                    _ => Ok(()),
                }
            });
        if let Err(error) = promoted {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping the earlier MCP stamp");
        }
        Self::release_reload(session_id);
    }

    /// Ends the hold without adopting what an unestablished replacement launched with.
    pub fn release_reload(session_id: &str) {
        if let Err(error) = crate::process::worker_registry::mcp_stamp_path(session_id)
            .and_then(|path| remove(path.with_extension(NEXT)))
        {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping an outdated MCP stamp");
        }
        if let Err(error) = Self::reload_path(session_id).and_then(remove) {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping an MCP reload mark");
        }
    }

    fn reload_path(session_id: &str) -> Result<PathBuf> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        Ok(path.with_extension("reload"))
    }

    /// Records what the worker being started launched with. A reload replacement's waits beside
    /// the approved stamp until it is established.
    pub fn commit(&self, session_id: &str) {
        if Self::reload_held(session_id) {
            let written = crate::process::worker_registry::mcp_stamp_path(session_id)
                .and_then(|path| self.write(&path.with_extension(NEXT)));
            if let Err(error) = written {
                tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping the earlier MCP stamp");
            }
        } else if let Err(error) = self.save(session_id) {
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

const STARTED_EMPTY: &str = "started_empty";
const KEEP_CONVERSATION: &str = "keep";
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

/// Over the servers a launch forwards, each with whether a header gets an unrecorded value and the
/// OAuth login it uses and whether that login had expired.
pub fn fingerprint<'a>(
    servers: impl Iterator<Item = (&'a ProjectMcpServer, bool, Option<(bool, McpAuthKeyId)>)>,
) -> String {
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
        stamp("approved").save("s").unwrap();
        for (establishes, expected) in [(false, "approved"), (true, "replacement")] {
            McpStamp::hold_reload("s", false).unwrap();
            stamp("replacement").commit("s");
            assert_eq!(stored(), "approved");
            if establishes {
                McpStamp::establish_reload("s");
            } else {
                McpStamp::release_reload("s");
            }
            assert_eq!(stored(), expected);
        }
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
