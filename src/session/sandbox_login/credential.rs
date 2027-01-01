//! The shared rotating credential an agent declares, read through JSON pointers.
//!
//! A declaration names where the expiry, the tokens and the subtree a login
//! replaces live; nothing here knows any agent's format.

use std::sync::LazyLock;

use aoe_plugin_api::agent_integration::{
    json_pointer_tokens, AgentCredentialDeclaration, CredentialTimeUnit, LoginOutputParser,
};
use serde_json::{Map, Value};

use super::{claude, now_ms, AgentLogin, CredentialState, HomeSeed, LaunchAuth, LoginOutput};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct Credential {
    declaration: AgentCredentialDeclaration,
    merge: Vec<String>,
}

impl Credential {
    /// `None` when the merge pointer is malformed, which manifest validation rejects.
    pub(crate) fn new(declaration: AgentCredentialDeclaration) -> Option<Self> {
        let merge = json_pointer_tokens(&declaration.merge_pointer)?;
        Some(Self { declaration, merge })
    }

    pub(crate) fn declaration(&self) -> &AgentCredentialDeclaration {
        &self.declaration
    }

    pub(crate) fn file(&self) -> &str {
        &self.declaration.file
    }

    pub(crate) fn keychain_service(&self) -> Option<&str> {
        self.declaration
            .keychain
            .as_ref()
            .map(|keychain| keychain.service.as_str())
    }

    /// A timestamp at `pointer` in milliseconds: an unsigned JSON integer only.
    fn millis(&self, value: &Value, pointer: &str) -> Option<u64> {
        let raw = value.pointer(pointer)?.as_u64()?;
        match self.declaration.expires_at_unit {
            CredentialTimeUnit::Seconds => raw.checked_mul(1000),
            CredentialTimeUnit::Milliseconds => Some(raw),
        }
    }

    /// The expiry (ms) of a credential a container could use, `None` when the
    /// content is not one. An expiry already past still counts: the refresh
    /// token renews it. A blanked token block is not one: a client that
    /// empties its tokens in place on a failed refresh leaves a shell that still
    /// parses and still carries an expiry (#3860). An expiry beyond the
    /// declared horizon is not one either: the shared file is writable from
    /// every sandbox, so a planted far-future one would outrank every later login.
    fn expires_at_in(&self, value: &Value, now_ms: u64) -> Option<u64> {
        let filled = |pointer: &String| {
            value
                .pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|token| !token.trim().is_empty())
        };
        if !self.declaration.required_nonblank_any.iter().any(filled) {
            return None;
        }
        let horizon = u64::from(self.declaration.max_days).saturating_mul(DAY_MS);
        self.millis(value, &self.declaration.expires_at_pointer)
            .filter(|expires_at| *expires_at <= now_ms.saturating_add(horizon))
    }

    pub(crate) fn expires_at(&self, content: &str, now_ms: u64) -> Option<u64> {
        self.expires_at_in(&serde_json::from_str(content).ok()?, now_ms)
    }

    /// `winner` with everything `existing` held beside the merge subtree kept,
    /// so a copy that wins on expiry does not drop what the agent stored in
    /// the file. Anything else is replaced whole: an `existing` that is not a
    /// JSON object, a winner without the subtree, or a path a non-object blocks.
    pub(crate) fn merge(&self, existing: Option<&str>, winner: &str) -> String {
        let merged = existing
            .and_then(|existing| serde_json::from_str::<Map<String, Value>>(existing).ok())
            .and_then(|mut merged| {
                let subtree = serde_json::from_str::<Value>(winner)
                    .ok()?
                    .pointer(&self.declaration.merge_pointer)?
                    .clone();
                let (last, parents) = self.merge.split_last()?;
                let mut node = &mut merged;
                for token in parents {
                    node = node
                        .entry(token.clone())
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()?;
                }
                node.insert(last.clone(), subtree);
                serde_json::to_string(&merged).ok()
            });
        merged.unwrap_or_else(|| winner.to_string())
    }

    pub(crate) fn state(&self, content: Option<&str>) -> CredentialState {
        let Some(value) = content.and_then(|c| serde_json::from_str::<Value>(c).ok()) else {
            return CredentialState::Unusable;
        };
        if self.expires_at_in(&value, now_ms()).is_none() {
            return CredentialState::Unusable;
        }
        CredentialState::Usable {
            refresh_expires_at: self
                .declaration
                .refresh_expires_at_pointer
                .as_deref()
                .and_then(|pointer| self.millis(&value, pointer)),
        }
    }

    pub(crate) fn usable(&self, content: Option<&str>) -> bool {
        matches!(self.state(content), CredentialState::Usable { .. })
    }

    /// Whether the launch uses the shared credential at all: a launch that sets
    /// any declared variable to a non-empty value (`"0"` included) is on another
    /// auth route, so it is not held for the login.
    pub(crate) fn needs(&self, auth: &LaunchAuth) -> bool {
        !self
            .declaration
            .other_auth_env
            .iter()
            .any(|key| auth.var(key).is_some())
    }

    #[cfg(test)]
    pub(crate) fn without_keychain(&self) -> Self {
        let mut credential = self.clone();
        credential.declaration.keychain = None;
        credential
    }
}

static BUNDLED_CREDENTIALS: LazyLock<Vec<(&'static str, Credential)>> = LazyLock::new(|| {
    crate::plugin::bundled_agents::credentials()
        .filter_map(|(tool, declaration)| Some((tool, Credential::new(declaration.clone())?)))
        .collect()
});

static BUNDLED_LOGINS: LazyLock<Vec<(&'static str, AgentLogin)>> = LazyLock::new(|| {
    BUNDLED_CREDENTIALS
        .iter()
        .filter_map(|(tool, credential)| {
            let login = credential.declaration.login.as_ref()?;
            let output: &'static LoginOutput = match login.output_parser {
                LoginOutputParser::Claude => &claude::OUTPUT,
            };
            Some((
                *tool,
                AgentLogin {
                    argv: login.argv.clone(),
                    home_seed: HomeSeed {
                        path: login.home_seed.file_name(),
                        content: crate::session::config::container_config::home_seed_content(
                            login.home_seed,
                        ),
                    },
                    credential,
                    output,
                    rejected_output: login
                        .rejected_output
                        .iter()
                        .map(|text| text.to_lowercase())
                        .collect(),
                },
            ))
        })
        .collect()
});

/// The credential the bundled fallback of `tool` declares; a takeover may only restate it.
pub(crate) fn bundled_credential(tool: &str) -> Option<&'static Credential> {
    BUNDLED_CREDENTIALS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, credential)| credential)
}

/// The sandbox login the bundled fallback of `tool` declares.
pub fn bundled_login(tool: &str) -> Option<&'static AgentLogin> {
    BUNDLED_LOGINS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, login)| login)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Measured: claude refuses these pastes itself and keeps running. A refusal by the server
    /// exits instead, so the exit status ends that one.
    #[test]
    fn claude_declares_every_refusal_that_keeps_the_client_running() {
        let login = bundled_login("claude").unwrap();
        for (output, rejected) in [
            // 2.1.294
            ("Invalid code. Please make sure the full code was copied.", true),
            // 2.1.357
            (
                "That doesn't look like the full code. Copy all of it, including the # in the middle.",
                true,
            ),
            (
                "That looks like a verification code. Enter it in your browser, on the page that asks for it.",
                true,
            ),
            (
                "That address only works in a browser on this machine. Open the sign-in address shown above instead",
                true,
            ),
            (
                "That's a web address, not the code. If it's a sign-in link, open it in your browser.",
                true,
            ),
            ("Login failed: Request failed with status code 400", false),
            (
                "Couldn't log in: That code wasn't accepted. It may be incomplete, expired, already used",
                false,
            ),
        ] {
            assert_eq!(login.rejected(output).is_some(), rejected, "{output}");
        }
    }

    #[test]
    fn an_expiry_in_seconds_reads_as_milliseconds_and_only_as_an_integer() {
        let mut declaration = bundled_credential("claude").unwrap().declaration.clone();
        let now = now_ms();
        let content = |expires: &str| {
            format!(r#"{{"claudeAiOauth":{{"accessToken":"a","expiresAt":{expires}}}}}"#)
        };
        let ms = Credential::new(declaration.clone()).unwrap();
        declaration.expires_at_unit = CredentialTimeUnit::Seconds;
        let s = Credential::new(declaration).unwrap();
        let secs = now / 1000;
        assert_eq!(
            s.expires_at(&content(&secs.to_string()), now),
            Some(secs * 1000)
        );
        assert_eq!(ms.expires_at(&content(&secs.to_string()), now), Some(secs));
        assert_eq!(ms.expires_at(&content(&now.to_string()), now), Some(now));
        assert_eq!(
            s.expires_at(&content(&now.to_string()), now),
            None,
            "past the horizon"
        );
        assert_eq!(s.expires_at(&content(&u64::MAX.to_string()), now), None);
        assert_eq!(ms.expires_at(&content(&format!("\"{now}\"")), now), None);
        assert_eq!(ms.expires_at(&content("1.5"), now), None);
    }

    #[test]
    fn a_nested_merge_pointer_replaces_only_its_subtree() {
        let mut declaration = bundled_credential("claude").unwrap().declaration.clone();
        declaration.merge_pointer = "/a/b".into();
        let credential = Credential::new(declaration).unwrap();
        let winner = r#"{"a":{"b":{"token":"new"}}}"#;
        let merged = |existing: &str| -> Value {
            serde_json::from_str(&credential.merge(Some(existing), winner)).unwrap()
        };
        assert_eq!(
            merged(r#"{"a":{"b":{"token":"old"},"c":1},"d":2}"#),
            serde_json::json!({"a":{"b":{"token":"new"},"c":1},"d":2})
        );
        assert_eq!(
            merged(r#"{"a":5}"#),
            serde_json::from_str::<Value>(winner).unwrap()
        );
    }
}
