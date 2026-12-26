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
    pub fingerprint: String,
}

impl McpStamp {
    pub fn load(session_id: &str) -> Option<Self> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id).ok()?;
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    pub fn forget(session_id: &str) -> Result<()> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        for kind in [STARTED_EMPTY, NOTICED] {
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

    pub fn release_reload(session_id: &str) {
        if let Err(error) = Self::reload_path(session_id).and_then(remove) {
            tracing::warn!(target: "acp.mcp", session = %session_id, %error, "keeping an MCP reload mark");
        }
    }

    fn reload_path(session_id: &str) -> Result<PathBuf> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        Ok(path.with_extension("reload"))
    }

    pub fn save(&self, session_id: &str) -> Result<()> {
        let path = crate::process::worker_registry::mcp_stamp_path(session_id)?;
        crate::session::atomic_write(&path, &serde_json::to_vec(self)?)
            .context("writing the MCP stamp")
    }
}

const STARTED_EMPTY: &str = "started_empty";
const KEEP_CONVERSATION: &str = "keep";
const NOTICED: &str = "noticed";

fn remove(path: PathBuf) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).context("removing an MCP stamp file")
        }
        _ => Ok(()),
    }
}

/// Over the servers a launch forwards, each with whether its headers go unexpanded and the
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
        let _rewriter = SlotGuard::install(RecordingRewriter::returning(Vec::new()));
        assert_ne!(
            probe(native.clone()).await,
            native,
            "a plugin's editing step"
        );
    }
}
