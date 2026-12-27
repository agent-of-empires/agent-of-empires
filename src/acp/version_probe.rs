use std::process::Stdio;
use std::time::Duration;

use semver::Version;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeStatus {
    Missing,
    Version { parsed: Version },
    Unparseable { raw: String },
    Failed { message: String },
    TimedOut,
}

pub fn extract_semver(raw: &str) -> Option<Version> {
    raw.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+'))
        .filter_map(|token| {
            let token = token.trim_start_matches('v');
            token
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
                .then(|| Version::parse(token).ok())
                .flatten()
        })
        .next()
}

pub async fn probe_binary_version(binary: &str) -> ProbeStatus {
    match which::which(binary) {
        Ok(path) => probe_path_version(&path).await,
        Err(_) => ProbeStatus::Missing,
    }
}

/// Whether the probe gets the host's `key`, as every default session does.
pub fn forwards_env_key(key: &std::ffi::OsStr) -> bool {
    use crate::session::environment::{host_env_key_inherited, HOST_BASE_ENV_KEYS};
    HOST_BASE_ENV_KEYS.iter().any(|name| key == *name) || host_env_key_inherited(key, false)
}

async fn probe_path_version(path: &std::path::Path) -> ProbeStatus {
    let session_env = std::env::vars_os().filter(|(key, _)| forwards_env_key(key));
    let child = tokio::process::Command::new(path)
        .arg("--version")
        .env_clear()
        .envs(session_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(e) => {
            return ProbeStatus::Failed {
                message: e.to_string(),
            }
        }
    };
    match tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let raw = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .trim()
            .to_string();
            if !output.status.success() {
                return ProbeStatus::Failed {
                    message: if raw.is_empty() {
                        format!("exited with {}", output.status)
                    } else {
                        raw
                    },
                };
            }
            match extract_semver(&raw) {
                Some(parsed) => ProbeStatus::Version { parsed },
                None => ProbeStatus::Unparseable { raw },
            }
        }
        Ok(Err(e)) => ProbeStatus::Failed {
            message: e.to_string(),
        },
        Err(_) => ProbeStatus::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    async fn probe_script(body: &str) -> ProbeStatus {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake-agent");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        probe_path_version(&path).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_reads_stderr_version() {
        let status = probe_script("echo 'fake 1.2.3' >&2").await;
        assert_eq!(
            status,
            ProbeStatus::Version {
                parsed: Version::new(1, 2, 3)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_forwards_only_a_default_sessions_env() {
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("AOE_TOKEN", "1.1.1"),
            ("ACME_UNRELATED", "2.2.2"),
            ("LANG", "3.3"),
            ("XDG_DATA_HOME", "3"),
        ]);
        let status = probe_script("echo \"$AOE_TOKEN $ACME_UNRELATED $LANG.$XDG_DATA_HOME\"").await;
        assert_eq!(
            status,
            ProbeStatus::Version {
                parsed: Version::new(3, 3, 3)
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_path_version_times_out_on_a_hung_binary() {
        // `exec` so dropping the child kills the sleep itself.
        let status = probe_script("while :; do :; done").await;
        assert_eq!(status, ProbeStatus::TimedOut);
    }
}
