//! The sandbox login: how an agent whose sandboxes share one rotating credential gets that
//! credential without reading the host's.
//!
//! An agent opts in by declaring its credential and login in its manifest. The helper
//! container, the gate and the CLI only call through the [`AgentLogin`] built from it.

use crate::containers::EnvEntry;

pub mod claude;
pub mod code;
pub mod credential;
pub mod helper;
#[cfg(any(test, debug_assertions))]
pub mod test_fake;

/// What a credential file holds, as the agent's integration reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialState {
    /// A login the sandboxes can use; `refresh_expires_at` (ms since the epoch) when the
    /// agent records one.
    Usable { refresh_expires_at: Option<u64> },
    /// Absent, empty, signed out or unreadable.
    Unusable,
}

/// The auth route one launch runs with: the environment its sandbox starts with, which
/// already carries the session's provider pick.
#[derive(Debug, Default)]
pub struct LaunchAuth {
    env: Vec<(String, String)>,
}

impl LaunchAuth {
    pub(crate) fn from_env(entries: &[EnvEntry]) -> Self {
        Self {
            env: entries
                .iter()
                .map(|entry| (entry.key().to_string(), entry.value().to_string()))
                .collect(),
        }
    }

    /// The value of `key` when the launch sets it to something.
    pub(crate) fn var(&self, key: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }
}

/// A file the login helper sees in its `HOME`, rewritten before every run.
#[derive(Debug)]
pub struct HomeSeed {
    /// Relative to the helper's `HOME`.
    pub path: &'static str,
    pub content: &'static str,
}

/// The host-owned reading of one login command's output.
#[derive(Debug)]
pub struct LoginOutput {
    /// The sign-in link in the client's output so far.
    pub login_url: fn(&str) -> Option<String>,
    /// The part of the client's output worth showing after a failure, with `secrets`
    /// redacted.
    pub failure_message: fn(&str, &[&str]) -> String,
}

/// The sandbox login of one agent, built from its declaration.
#[derive(Debug)]
pub struct AgentLogin {
    /// The command run in the helper container.
    pub argv: Vec<String>,
    /// Mounted privately into the helper so the client skips its first-run flow.
    pub home_seed: HomeSeed,
    /// The credential the login fills.
    pub credential: &'static credential::Credential,
    pub output: &'static LoginOutput,
    /// Declared output, lowercased, that means the client refused a code and kept running.
    pub rejected_output: Vec<String>,
}

/// Milliseconds since the epoch.
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl AgentLogin {
    pub(crate) fn state(&self, content: Option<&str>) -> CredentialState {
        self.credential.state(content)
    }

    pub(crate) fn usable(&self, content: Option<&str>) -> bool {
        self.credential.usable(content)
    }

    /// The declared refusal text `output` holds, if any.
    pub(crate) fn rejected(&self, output: &str) -> Option<&str> {
        let output = output.to_lowercase();
        self.rejected_output
            .iter()
            .find(|text| output.contains(*text))
            .map(String::as_str)
    }
}

/// A second integration with nothing in common with Claude's: another command, credential
/// layout, expiry unit, output and auth route. The generic gate, seeding and helper run
/// through it in their tests without touching `claude.rs`.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::LazyLock;

    use aoe_plugin_api::agent_integration::{AgentCredentialDeclaration, CredentialTimeUnit};

    use super::credential::Credential;
    use super::*;

    pub(crate) const CREDENTIAL_FILE: &str = "auth.json";

    static CREDENTIAL: LazyLock<Credential> = LazyLock::new(|| {
        Credential::new(AgentCredentialDeclaration {
            mount: ".fake-agent".into(),
            file: CREDENTIAL_FILE.into(),
            expires_at_pointer: "/fake/expires".into(),
            expires_at_unit: CredentialTimeUnit::Seconds,
            required_nonblank_any: vec!["/fake/token".into()],
            merge_pointer: "/fake".into(),
            refresh_expires_at_pointer: None,
            max_days: 1,
            other_auth_env: vec!["FAKE_AGENT_API_KEY".into()],
            keychain: None,
            login: None,
        })
        .unwrap()
    });

    static OUTPUT: LoginOutput = LoginOutput {
        login_url: |output| {
            output
                .lines()
                .find_map(|line| line.strip_prefix("SIGNIN "))
                .map(str::to_string)
        },
        failure_message: |output, _secrets| output.trim().to_string(),
    };

    pub static LOGIN: LazyLock<AgentLogin> = LazyLock::new(|| AgentLogin {
        argv: vec!["fake-agent".into(), "signin".into(), "--device".into()],
        home_seed: HomeSeed {
            path: ".fake-agent/seed.txt",
            content: "seeded",
        },
        credential: &CREDENTIAL,
        output: &OUTPUT,
        rejected_output: vec!["bad code".into()],
    });
}
