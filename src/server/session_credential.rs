//! Per-session MCP credential: `hex(HMAC-SHA256(secret, session_id))`.
//!
//! The secret is generated once and persists for the life of the app directory, so a minted
//! credential never needs rotating. `verify` callers additionally require the session to be
//! live, which only suspends the credential: restoring an archived or trashed session makes a
//! previously leaked credential valid again. The 0600 secret file is readable by any process of
//! the same user.

use std::path::Path;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::secure_store::{check_path_security, write_private};
use crate::session::mcp::mcp_auth::McpAuthKeyId;

type HmacSha256 = Hmac<Sha256>;

const SECRET_LEN: usize = 32;
const PLUGIN_SERVER_DOMAIN: &[u8] = b"aoe-plugin-mcp-v1";
const SCOPED_MCP_DOMAIN: &[u8] = b"aoe-scoped-mcp-v1";
const OAUTH_PROXY_DOMAIN: &[u8] = b"aoe-mcp-oauth-proxy-v1";

pub struct McpSessionSecret([u8; SECRET_LEN]);

pub struct McpSecrets {
    pub session: Option<std::sync::Arc<McpSessionSecret>>,
    pub oauth_proxy: Option<std::sync::Arc<McpSessionSecret>>,
}

impl McpSecrets {
    pub fn load(app_dir: anyhow::Result<std::path::PathBuf>, plugin_endpoints: bool) -> Self {
        let loaded = app_dir
            .and_then(|dir| McpSessionSecret::load_or_generate(&dir.join("mcp_session_secret")));
        let secret = match loaded {
            Ok(secret) => Some(std::sync::Arc::new(secret)),
            Err(e) => {
                tracing::warn!(target: "http.middleware",
                    error = format!("{e:#}"),
                    "MCP session credentials disabled: failed to load the secret");
                None
            }
        };
        Self {
            session: secret.clone().filter(|_| plugin_endpoints),
            oauth_proxy: secret,
        }
    }
}

impl McpSessionSecret {
    /// Load the secret from `path`, or generate and persist a new one if it does not exist yet.
    pub fn load_or_generate(path: &Path) -> anyhow::Result<Self> {
        check_path_security(path)?;
        match std::fs::read(path) {
            Ok(bytes) => {
                let bytes: [u8; SECRET_LEN] = bytes
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("mcp session secret file is corrupt"))?;
                Ok(Self(bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                use rand::RngExt;
                let mut bytes = [0u8; SECRET_LEN];
                rand::rng().fill(&mut bytes);
                write_private(path, &bytes)?;
                Ok(Self(bytes))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The bearer credential for `session_id`.
    pub fn credential_for(&self, session_id: &str) -> String {
        self.hex_hmac(session_id.as_bytes())
    }

    /// The bearer credential for one plugin MCP server in one session. The length-prefixed,
    /// domain-tagged input cannot collide with `credential_for` or across part boundaries.
    pub fn plugin_server_credential_for(
        &self,
        plugin_id: &str,
        server: &str,
        session_id: &str,
    ) -> String {
        let mut input = PLUGIN_SERVER_DOMAIN.to_vec();
        for part in [plugin_id, server, session_id] {
            input.extend_from_slice(&(part.len() as u32).to_be_bytes());
            input.extend_from_slice(part.as_bytes());
        }
        self.hex_hmac(&input)
    }

    /// The credential an injected `aoe` entry carries for `session_id`. Distinct from
    /// `credential_for`, which never passes the passphrase login: this one does, on `/mcp`
    /// alone, so the daemon confines its holder to that session and the sessions it started.
    pub fn scoped_mcp_credential_for(&self, session_id: &str) -> String {
        let mut input = SCOPED_MCP_DOMAIN.to_vec();
        input.extend_from_slice(&(session_id.len() as u32).to_be_bytes());
        input.extend_from_slice(session_id.as_bytes());
        self.hex_hmac(&input)
    }

    /// Whether `presented` is the scoped `/mcp` credential for `session_id`, compared in
    /// constant time.
    pub fn verify_scoped_mcp(&self, session_id: &str, presented: &str) -> bool {
        super::auth::constant_time_eq(&self.scoped_mcp_credential_for(session_id), presented)
    }

    /// Whether `presented` is the plugin-server credential for the tuple, compared in constant time.
    pub fn verify_plugin_server(
        &self,
        plugin_id: &str,
        server: &str,
        session_id: &str,
        presented: &str,
    ) -> bool {
        super::auth::constant_time_eq(
            &self.plugin_server_credential_for(plugin_id, server, session_id),
            presented,
        )
    }

    pub fn oauth_proxy_credential_for(&self, session_id: &str, key_id: &McpAuthKeyId) -> String {
        let mut input = OAUTH_PROXY_DOMAIN.to_vec();
        for part in [key_id.as_str(), session_id] {
            input.extend_from_slice(&(part.len() as u32).to_be_bytes());
            input.extend_from_slice(part.as_bytes());
        }
        self.hex_hmac(&input)
    }

    pub fn verify_oauth_proxy(
        &self,
        session_id: &str,
        key_id: &McpAuthKeyId,
        presented: &str,
    ) -> bool {
        super::auth::constant_time_eq(
            &self.oauth_proxy_credential_for(session_id, key_id),
            presented,
        )
    }

    fn hex_hmac(&self, input: &[u8]) -> String {
        let mut mac =
            HmacSha256::new_from_slice(&self.0).expect("HMAC-SHA256 accepts a 32-byte key");
        mac.update(input);
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Whether `presented` is the credential for `session_id`, compared in constant time.
    pub fn verify(&self, session_id: &str, presented: &str) -> bool {
        super::auth::constant_time_eq(&self.credential_for(session_id), presented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_is_deterministic_and_session_scoped() {
        let secret = McpSessionSecret([0x42; SECRET_LEN]);
        let a = secret.credential_for("session-a");
        assert_eq!(a, secret.credential_for("session-a"));
        assert_ne!(a, secret.credential_for("session-b"));
    }

    #[test]
    fn verify_accepts_only_the_matching_session_and_credential() {
        let secret = McpSessionSecret([0x7; SECRET_LEN]);
        let cred = secret.credential_for("session-a");
        assert!(secret.verify("session-a", &cred));
        assert!(!secret.verify("session-b", &cred), "wrong session id");
        assert!(!secret.verify("session-a", "garbage"), "wrong credential");
    }

    #[test]
    fn scoped_mcp_credential_is_distinct_from_every_other_credential() {
        let secret = McpSessionSecret([0x42; SECRET_LEN]);
        let scoped = secret.scoped_mcp_credential_for("sess");
        assert_eq!(scoped, secret.scoped_mcp_credential_for("sess"));
        assert_ne!(scoped, secret.scoped_mcp_credential_for("other"));
        assert_ne!(scoped, secret.credential_for("sess"));
        assert_ne!(
            scoped,
            secret.plugin_server_credential_for("plug", "srv", "sess")
        );
        assert!(secret.verify_scoped_mcp("sess", &scoped));
        assert!(!secret.verify_scoped_mcp("other", &scoped));
        assert!(!secret.verify_scoped_mcp("sess", &secret.credential_for("sess")));
        assert!(!secret.verify("sess", &scoped));
    }

    #[test]
    fn plugin_server_credential_is_deterministic_and_tuple_scoped() {
        let secret = McpSessionSecret([0x42; SECRET_LEN]);
        let base = secret.plugin_server_credential_for("plug", "srv", "sess");
        assert_eq!(
            base,
            secret.plugin_server_credential_for("plug", "srv", "sess")
        );
        assert_ne!(
            base,
            secret.plugin_server_credential_for("other", "srv", "sess")
        );
        assert_ne!(
            base,
            secret.plugin_server_credential_for("plug", "other", "sess")
        );
        assert_ne!(
            base,
            secret.plugin_server_credential_for("plug", "srv", "other")
        );
        assert_ne!(base, secret.credential_for("sess"));
    }

    #[test]
    fn plugin_server_credential_resists_boundary_shifts() {
        let secret = McpSessionSecret([0x42; SECRET_LEN]);
        let creds = [
            secret.plugin_server_credential_for("a:b", "c", ""),
            secret.plugin_server_credential_for("a", "b:c", ""),
            secret.plugin_server_credential_for("a", "b", "c"),
            secret.plugin_server_credential_for("ab", "c", ""),
            secret.plugin_server_credential_for("a", "bc", ""),
        ];
        for (i, a) in creds.iter().enumerate() {
            for b in &creds[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn verify_plugin_server_accepts_only_the_matching_tuple() {
        let secret = McpSessionSecret([0x7; SECRET_LEN]);
        let cred = secret.plugin_server_credential_for("plug", "srv", "sess");
        assert!(secret.verify_plugin_server("plug", "srv", "sess", &cred));
        assert!(!secret.verify_plugin_server("plug", "srv", "sess", "garbage"));
        assert!(!secret.verify_plugin_server("other", "srv", "sess", &cred));
        assert!(!secret.verify_plugin_server("plug", "other", "sess", &cred));
        assert!(!secret.verify_plugin_server("plug", "srv", "other", &cred));
        assert!(!secret.verify("sess", &cred), "must not work on /mcp");
    }

    #[test]
    fn oauth_proxy_credential_is_scoped_to_session_and_key() {
        let secret = McpSessionSecret([0x7; SECRET_LEN]);
        let key = McpAuthKeyId::parse(&"a".repeat(64)).unwrap();
        let other_key = McpAuthKeyId::parse(&"b".repeat(64)).unwrap();
        let cred = secret.oauth_proxy_credential_for("sess", &key);
        assert_eq!(cred, secret.oauth_proxy_credential_for("sess", &key));
        assert!(secret.verify_oauth_proxy("sess", &key, &cred));
        assert!(!secret.verify_oauth_proxy("sess", &key, "garbage"));
        assert!(!secret.verify_oauth_proxy("other", &key, &cred));
        assert!(!secret.verify_oauth_proxy("sess", &other_key, &cred));
        assert!(!secret.verify("sess", &cred));
        assert!(!secret.verify_plugin_server(key.as_str(), "sess", "sess", &cred));
        let plugin = secret.plugin_server_credential_for(key.as_str(), "", "sess");
        assert!(!secret.verify_oauth_proxy("sess", &key, &plugin));
        assert!(!secret.verify_oauth_proxy("sess", &key, &secret.credential_for("sess")));
        let scoped = secret.scoped_mcp_credential_for("sess");
        assert!(!secret.verify_oauth_proxy("sess", &key, &scoped));
        assert!(!secret.verify_scoped_mcp("sess", &cred));
    }

    #[test]
    fn load_or_generate_persists_across_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_session_secret");

        let first = McpSessionSecret::load_or_generate(&path).unwrap();
        assert!(path.exists());
        let second = McpSessionSecret::load_or_generate(&path).unwrap();

        assert_eq!(
            first.credential_for("session-a"),
            second.credential_for("session-a"),
            "reloading must not mint a new secret"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_or_generate_writes_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_session_secret");
        McpSessionSecret::load_or_generate(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    fn write_secret_file(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn load_or_generate_rejects_a_corrupt_secret_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_session_secret");
        write_secret_file(&path, b"too short");

        let err = McpSessionSecret::load_or_generate(&path).err().unwrap();
        assert!(err.to_string().contains("corrupt"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn load_or_generate_refuses_an_unsafe_existing_secret() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let set_mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        let loose = dir.path().join("loose");
        write_secret_file(&loose, &[7; SECRET_LEN]);
        set_mode(&loose, 0o644);
        assert!(
            McpSessionSecret::load_or_generate(&loose).is_err(),
            "0644 file"
        );

        let target = dir.path().join("target");
        write_secret_file(&target, &[7; SECRET_LEN]);
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(
            McpSessionSecret::load_or_generate(&link).is_err(),
            "symlink"
        );

        let open_parent = dir.path().join("open_parent");
        std::fs::create_dir(&open_parent).unwrap();
        let inside = open_parent.join("mcp_session_secret");
        write_secret_file(&inside, &[7; SECRET_LEN]);
        set_mode(&open_parent, 0o770);
        assert!(
            McpSessionSecret::load_or_generate(&inside).is_err(),
            "group-writable parent"
        );
        let fresh = open_parent.join("fresh");
        assert!(McpSessionSecret::load_or_generate(&fresh).is_err());
        assert!(
            !fresh.exists(),
            "no secret is generated in a group-writable parent"
        );
    }
}
