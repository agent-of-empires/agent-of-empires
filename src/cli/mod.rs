//! CLI command implementations

pub mod acp;
pub mod acp_history;
pub mod add;
pub mod agents;
pub mod cityhall;
pub mod daemon_start;
pub mod definition;
pub mod extract_session_id;
pub mod graft;
pub mod group;
pub mod hooks;
pub mod init;
pub mod killall;
pub mod list;
pub mod log_level;
pub mod logs;
pub mod mcp;
pub mod migrate;
pub mod output;
pub mod pair;
pub mod plugin;
pub mod profile;
pub mod project;
pub mod ps;
pub mod remove;
pub mod runtime_read;
pub mod sandbox;
pub mod send;
pub mod serve;
pub mod service;
pub mod session;
pub mod session_move;
pub mod settings;
pub mod setup;
pub mod skill;
pub mod sounds;
pub mod status;
pub mod suggest;
pub mod telemetry;
pub mod theme;
pub mod tmux;
pub mod uninstall;
pub mod update;
pub mod url;
pub mod worktree;

pub use definition::{command_name, Cli, Commands, DaemonCommands};

/// Ends the process with this status; the command already printed its output.
#[derive(Debug, thiserror::Error)]
#[error("exit status {0}")]
pub struct Exit(pub i32);

pub(crate) fn color_enabled() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

pub(crate) fn lifecycle_notice_line(indent: &str, notice: &str) -> String {
    if color_enabled() {
        format!("{indent}\x1b[33m⚠ {notice}\x1b[0m")
    } else {
        format!("{indent}⚠ {notice}")
    }
}

use crate::daemon::{lookup_session, SessionRef};
#[cfg(test)]
use crate::session::Instance;
pub(crate) use crate::util::truncate_id;
use anyhow::Result;

/// A client for the Daemon, auto-started when none runs (ADR 0004).
pub(crate) async fn daemon_client() -> Result<crate::acp::client::HttpClient> {
    let endpoint = crate::cli::daemon_start::require_daemon().await?;
    Ok(crate::acp::client::HttpClient::new(endpoint)?)
}

/// A profile or project write on the epoch-checked Daemon routes. The Daemon,
/// auto-started when none runs, validates profiles, paths and names against its
/// own store and answers with its own message.
pub(crate) async fn runtime_write(
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value> {
    let endpoint = crate::cli::daemon_start::require_config_daemon().await?;
    let client = crate::acp::client::HttpClient::new(endpoint)?;
    // Its client carries the passphrase session, which a bare endpoint's does not.
    let info = client.daemon_client().await?.runtime_info().await?;
    anyhow::ensure!(
        info.protocol_version == crate::daemon::RUNTIME_PROTOCOL_VERSION,
        "Daemon runtime protocol is incompatible"
    );
    Ok(client
        .mutate_with(method, path, |request| {
            let request = request.header(crate::daemon::RUNTIME_EPOCH_HEADER, &info.epoch);
            match &body {
                Some(body) => request.json(body),
                None => request,
            }
        })
        .await?)
}

async fn maintenance_daemon(
    operation: &str,
    supported: impl FnOnce(&crate::daemon::RuntimeInfo) -> bool,
) -> Result<(crate::daemon::DaemonClient, crate::daemon::RuntimeInfo)> {
    let (client, info) = maintenance_client(operation, supported).await?;
    anyhow::ensure!(
        info.health == crate::daemon::RuntimeHealth::Healthy,
        "Daemon runtime is not ready"
    );
    Ok((client, info))
}

async fn maintenance_client(
    operation: &str,
    supported: impl FnOnce(&crate::daemon::RuntimeInfo) -> bool,
) -> Result<(crate::daemon::DaemonClient, crate::daemon::RuntimeInfo)> {
    anyhow::ensure!(
        !matches!(
            std::env::var("AOE_DAEMON_URL"),
            Err(std::env::VarError::NotUnicode(_))
        ),
        "AOE_DAEMON_URL must be valid UTF-8"
    );
    let endpoint = daemon_start::require_config_daemon().await?;
    let (client, info, _) = crate::acp::client::HttpClient::new(endpoint)?
        .runtime_mutation_client()
        .await?;
    anyhow::ensure!(
        info.protocol_version == crate::daemon::RUNTIME_PROTOCOL_VERSION,
        "Daemon runtime protocol is incompatible; match CLI and Daemon versions"
    );
    anyhow::ensure!(
        supported(&info),
        "Daemon does not support {operation}; upgrade the Daemon"
    );
    Ok((client, info))
}

fn maintenance_preview_error(error: crate::daemon::DaemonClientError) -> anyhow::Error {
    if matches!(error, crate::daemon::DaemonClientError::Timeout) {
        anyhow::anyhow!("Preview timed out. No Sessions or worktrees were changed.")
    } else {
        anyhow::anyhow!("{}", terminal_text(&error.to_string()))
    }
}

fn maintenance_outcome_uncertain(error: &crate::daemon::DaemonClientError) -> bool {
    use crate::daemon::{ApiErrorCode, DaemonClientError};
    match error {
        DaemonClientError::Status {
            code: Some(code), ..
        } => *code == ApiErrorCode::OutcomeUnconfirmed,
        DaemonClientError::Status { status, .. } => {
            !status.is_client_error() || *status == reqwest::StatusCode::REQUEST_TIMEOUT
        }
        _ => true,
    }
}

fn maintenance_apply_error(error: crate::daemon::DaemonClientError) -> anyhow::Error {
    let message = anyhow::anyhow!("{}", terminal_text(&error.to_string()));
    if maintenance_outcome_uncertain(&error) {
        message.context("Outcome unconfirmed; inspect the same Daemon before trying again")
    } else {
        message
    }
}

pub fn resolve_session<'a, S: SessionRef>(identifier: &str, instances: &'a [S]) -> Result<&'a S> {
    lookup_session(identifier, instances.iter().enumerate())
        .map(|(_, row)| row)
        .map_err(|error| anyhow::anyhow!("{}", error.display_for(identifier)))
}

pub(crate) fn terminal_text(value: &str) -> std::borrow::Cow<'_, str> {
    let Some((start, _)) = value.char_indices().find(|(_, ch)| ch.is_control()) else {
        return std::borrow::Cow::Borrowed(value);
    };
    let mut clean = String::with_capacity(value.len());
    clean.push_str(&value[..start]);
    clean.extend(value[start..].chars().filter(|ch| !ch.is_control()));
    std::borrow::Cow::Owned(clean)
}

pub fn truncate(s: &str, max: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max {
        s.to_string()
    } else if max <= 3 {
        s.chars().take(max).collect()
    } else {
        let truncated: String = s.chars().take(max - 3).collect();
        format!("{}...", truncated)
    }
}

#[cfg(test)]
fn patch_instance<F, R>(instances: &mut [Instance], identifier: &str, f: F) -> Result<R>
where
    F: FnOnce(&mut Instance) -> Result<R>,
{
    let id = resolve_session(identifier, instances)?.id.clone();
    let inst = instances
        .iter_mut()
        .find(|i| i.id == id)
        .expect("resolve_session returned an id that is no longer in instances");
    f(inst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::claim::purge_restored_row_must_be_kept;

    #[test]
    fn resolve_session_matches_daemon_rows() {
        let row = |id: &str, title: &str, path: &str| -> crate::daemon::SessionResponse {
            serde_json::from_value(serde_json::json!({
                "id": id, "title": title, "project_path": path
            }))
            .unwrap()
        };
        let rows = [
            row("abc1", "one", "/p/one"),
            row("abc2", "two", "/p/two"),
            row("xyz9", "three", "/p/three"),
        ];
        for (identifier, expected) in [
            ("abc2", "abc2"),
            ("xy", "xyz9"),
            ("one", "abc1"),
            ("/p/two", "abc2"),
        ] {
            assert_eq!(resolve_session(identifier, &rows).unwrap().id, expected);
        }
        let ambiguous = resolve_session("abc", &rows).unwrap_err().to_string();
        assert!(ambiguous.contains("matches 2 sessions"), "{ambiguous}");
        assert!(resolve_session("nope", &rows).is_err());
    }

    #[test]
    fn patch_instance_resolves_by_id_or_title_and_rejects_an_ambiguous_prefix() {
        let rows = || {
            vec![
                Instance::new("alpha", "/tmp/a"),
                Instance::new("beta", "/tmp/b"),
            ]
        };

        let mut v = rows();
        let target_id = v[1].id.clone();
        patch_instance(&mut v, &target_id, |i| {
            i.title = "hit".to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(v[1].title, "hit");
        assert_eq!(v[0].title, "alpha", "the other row is untouched");

        let mut v = rows();
        patch_instance(&mut v, "beta", |i| {
            i.title = "renamed".to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(v[1].title, "renamed");

        let mut v = rows();
        v[0].id = "abcdef-1".to_string();
        v[1].id = "abcdef-2".to_string();
        let err = patch_instance(&mut v, "abcdef", |_| Ok(())).unwrap_err();
        assert!(
            err.to_string().contains("Ambiguous"),
            "expected ambiguity error, got: {err}"
        );
    }

    #[test]
    fn purge_keeps_only_rows_restored_after_a_trashed_snapshot() {
        assert!(purge_restored_row_must_be_kept(true, false));
        assert!(!purge_restored_row_must_be_kept(true, true));
        assert!(!purge_restored_row_must_be_kept(false, false));
        assert!(!purge_restored_row_must_be_kept(false, true));
    }
}
