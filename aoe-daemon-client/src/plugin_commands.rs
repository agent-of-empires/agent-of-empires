//! Catalog and result-bearing invocation on the plugin command routes.

use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::{decode_json_bounded, transport::path_segment, DaemonClient, DaemonClientError};

pub const PLUGIN_CLI_VERSION: u32 = 1;
pub const PLUGIN_CLI_DEADLINE: Duration = Duration::from_secs(30);
pub const PLUGIN_CLI_MAX_ARGS: usize = 128;
pub const PLUGIN_CLI_MAX_ARG_BYTES: usize = 16 * 1024;
pub const PLUGIN_CLI_MAX_OUTPUT_BYTES: usize = 64 * 1024;

// A JSON string can spend six wire bytes on one logical byte (e.g. "\u0000").
const RESULT_WIRE_LIMIT: usize = 6 * PLUGIN_CLI_MAX_OUTPUT_BYTES + 1024;
const INVOKE_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug, Deserialize)]
pub struct PluginCommandCatalog {
    pub commands: Vec<PluginCommandEntry>,
}

/// Shared catalog fields. UI clients also receive keybinds and client actions.
#[derive(Debug, Serialize, Deserialize)]
pub struct PluginCommandEntry {
    pub fqid: String,
    pub plugin_id: String,
    pub id: String,
    pub title: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli: Option<PluginCliSupport>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginCliSupport {
    pub version: u32,
    pub context: PluginCliContext,
    pub verb: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<PluginCliGroup>,
}

impl PluginCliSupport {
    pub fn supports_v1(&self) -> bool {
        self.version == PLUGIN_CLI_VERSION && self.context != PluginCliContext::Unsupported
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginCliContext {
    Daemon,
    Session,
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginCliGroup {
    pub verb: String,
    pub about: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCliRequest {
    // The legacy endpoint requires a top-level session_id. Keep it nested here.
    pub cli: PluginCliInvocation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginCliInvocation {
    pub version: u32,
    pub plugin_id: String,
    pub command_id: String,
    pub argv: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl PluginCliInvocation {
    pub fn fqid(&self) -> String {
        format!("plugin.{}.{}", self.plugin_id, self.command_id)
    }
}

pub fn plugin_cli_argv_fits(argv: &[String]) -> bool {
    argv.len() <= PLUGIN_CLI_MAX_ARGS
        && argv
            .iter()
            .try_fold(PLUGIN_CLI_MAX_ARG_BYTES, |remaining, arg| {
                remaining.checked_sub(arg.len())
            })
            .is_some()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PluginCliResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

impl PluginCliResult {
    pub fn valid(&self) -> bool {
        (0..=124).contains(&self.exit_code)
            && self.stdout.len().saturating_add(self.stderr.len()) <= PLUGIN_CLI_MAX_OUTPUT_BYTES
    }
}

impl DaemonClient {
    pub async fn plugin_command_catalog(&self) -> Result<PluginCommandCatalog, DaemonClientError> {
        let url = self
            .sessions_url
            .join("plugins/commands")
            .map_err(|_| DaemonClientError::Transport)?;
        let response = self.request_response(self.http.get(url)).await?;
        if response.status() == StatusCode::OK
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_some_and(|value| value.as_bytes().starts_with(b"text/html"))
        {
            // Older Web-enabled Daemons can answer unknown paths with the dashboard.
            return Err(DaemonClientError::Status {
                status: StatusCode::NOT_FOUND,
                code: None,
                body: String::new(),
                truncated: false,
            });
        }
        crate::decode_json(response).await
    }

    pub async fn invoke_plugin_cli(
        &self,
        body: &PluginCliRequest,
    ) -> Result<PluginCliResult, DaemonClientError> {
        let fqid = body.cli.fqid();
        let url = self
            .sessions_url
            .join(&format!("plugins/commands/{}/invoke", path_segment(&fqid)?))
            .map_err(|_| DaemonClientError::Transport)?;
        let response = self
            .request_response(self.http.post(url).timeout(INVOKE_TIMEOUT).json(body))
            .await?;
        if response.status() != StatusCode::OK {
            return Err(DaemonClientError::Status {
                status: response.status(),
                code: None,
                body: String::new(),
                truncated: false,
            });
        }
        decode_json_bounded(response, RESULT_WIRE_LIMIT).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cli_request_cannot_be_a_legacy_notification_even_with_a_session() {
        #[derive(Deserialize)]
        struct Legacy {
            session_id: String,
        }

        let request = PluginCliRequest {
            cli: PluginCliInvocation {
                version: PLUGIN_CLI_VERSION,
                plugin_id: "acme.tools".into(),
                command_id: "status".into(),
                argv: vec!["hello world".into(), "".into(), "é".into(), "--flag".into()],
                session_id: Some("session-123".into()),
            },
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["cli"]["session_id"], "session-123");
        assert!(serde_json::from_value::<Legacy>(json).is_err());
        let ui: Legacy = serde_json::from_value(json!({"session_id":"session-123"})).unwrap();
        assert_eq!(ui.session_id, "session-123");
    }

    #[test]
    fn limits_count_logical_utf8_across_tokens_and_streams() {
        let mut argv = vec![String::new(); 127];
        argv.push("é".repeat(8192));
        assert!(plugin_cli_argv_fits(&argv));
        argv[127].push('x');
        assert!(!plugin_cli_argv_fits(&argv));
        argv[127].pop();
        argv.push(String::new());
        assert!(!plugin_cli_argv_fits(&argv));

        let mut result = PluginCliResult {
            stdout: "\0".repeat(32768),
            stderr: "é".repeat(16384),
            exit_code: 0,
        };
        assert!(serde_json::to_vec(&result).unwrap().len() <= RESULT_WIRE_LIMIT);
        for code in 0..=124 {
            result.exit_code = code;
            assert!(result.valid());
        }
        for code in [-1, 125, 130] {
            result.exit_code = code;
            assert!(!result.valid());
        }
        result.exit_code = 0;
        result.stderr.push('x');
        assert!(!result.valid());
    }
}
