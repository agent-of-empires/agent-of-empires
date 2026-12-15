use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::mcp_auth::{McpAuthKey, McpAuthKeyId};
use crate::session::storage::LockedDataFile;

#[derive(Clone, Serialize, Deserialize)]
pub struct ClientRegistration {
    pub client_id: String,
    pub client_secret: Option<String>,
    #[serde(default)]
    pub secret_in_body: bool,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub revocation_endpoint: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub issued_at: Option<u64>,
    pub refresh_token: Option<String>,
}

impl std::fmt::Debug for ClientRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientRegistration")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("issued_at", &self.issued_at)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredLogin {
    pub key: McpAuthKey,
    pub resource: String,
    pub client: ClientRegistration,
    pub auth_server: AuthServerMetadata,
    pub scopes: Vec<String>,
    pub token: Option<TokenSet>,
    pub needs_login: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLoginSummary {
    pub id: McpAuthKeyId,
    pub key: McpAuthKey,
    pub scopes: Vec<String>,
    pub has_token: bool,
    pub expires_at: Option<u64>,
    pub needs_login: bool,
}

pub struct McpAuthStore {
    path: PathBuf,
}

type Logins = BTreeMap<String, StoredLogin>;

impl McpAuthStore {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating MCP auth directory {}", dir.display()))?;
        Ok(Self {
            path: dir.join("mcp_auth.json"),
        })
    }

    fn read(&self) -> Result<Logins> {
        let content = LockedDataFile::open(&self.path)?.read()?;
        match content.as_deref().map(str::trim) {
            None | Some("") => Ok(Logins::new()),
            Some(content) => parse(content),
        }
    }

    fn update<R>(&self, mutate: impl FnOnce(&mut Logins) -> R) -> Result<R> {
        let committed = LockedDataFile::open(&self.path)?.update(
            parse,
            |logins| Ok(serde_json::to_string_pretty(logins)?),
            |logins| Ok::<_, anyhow::Error>(mutate(logins)),
        )?;
        committed.map(|(result, _)| result)
    }

    pub fn get(&self, id: &McpAuthKeyId) -> Result<Option<StoredLogin>> {
        Ok(self.read()?.remove(id.as_str()))
    }

    pub fn put(&self, login: StoredLogin) -> Result<()> {
        let id = login.key.id();
        self.update(|logins| {
            logins.insert(id.as_str().to_string(), login);
        })
    }

    pub fn remove(&self, id: &McpAuthKeyId) -> Result<bool> {
        self.update(|logins| logins.remove(id.as_str()).is_some())
    }

    pub fn list(&self) -> Result<Vec<StoredLoginSummary>> {
        Ok(self
            .read()?
            .into_values()
            .map(StoredLogin::into_summary)
            .collect())
    }
}

impl StoredLogin {
    pub fn into_summary(self) -> StoredLoginSummary {
        StoredLoginSummary {
            id: self.key.id(),
            has_token: self.token.is_some(),
            expires_at: self.token.as_ref().and_then(|token| token.expires_at),
            needs_login: self.needs_login,
            scopes: self.scopes,
            key: self.key,
        }
    }
}

fn parse(content: &str) -> Result<Logins> {
    let logins: Logins = serde_json::from_str(content).context("parsing mcp_auth.json")?;
    if logins
        .iter()
        .any(|(id, login)| login.key.id().as_str() != id)
    {
        anyhow::bail!("mcp_auth.json files a login under another server's key");
    }
    Ok(logins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mcp::mcp_model::McpProvenance;
    use std::os::unix::fs::PermissionsExt;

    fn login(name: &str, token: Option<&str>) -> StoredLogin {
        let url = format!("https://example.com/{name}");
        StoredLogin {
            key: McpAuthKey::new(&McpProvenance::Global, None, name, &url).unwrap(),
            resource: url,
            client: ClientRegistration {
                client_id: "client-1".to_string(),
                client_secret: Some("client-secret-value".to_string()),
                secret_in_body: false,
                redirect_uri: "http://127.0.0.1:1/callback".to_string(),
            },
            auth_server: AuthServerMetadata {
                issuer: "https://auth.example.com".to_string(),
                authorization_endpoint: "https://auth.example.com/authorize".to_string(),
                token_endpoint: "https://auth.example.com/token".to_string(),
                registration_endpoint: None,
                revocation_endpoint: None,
            },
            scopes: vec!["read".to_string()],
            token: token.map(|t| TokenSet {
                access_token: t.to_string(),
                expires_at: Some(42),
                issued_at: Some(12),
                refresh_token: Some("refresh-token-value".to_string()),
            }),
            needs_login: false,
        }
    }

    #[test]
    fn store_round_trips_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = McpAuthStore::open(dir.path()).unwrap();
        let first = login("docs", Some("access-token-value"));
        let id = first.key.id();
        assert!(store.get(&id).unwrap().is_none());

        store.put(first).unwrap();
        store.put(login("other", None)).unwrap();

        let got = store.get(&id).unwrap().unwrap();
        assert_eq!(got.key.name(), "docs");
        assert_eq!(got.token.unwrap().access_token, "access-token-value");
        assert_eq!(
            got.client.client_secret.as_deref(),
            Some("client-secret-value")
        );

        let mut summaries = store.list().unwrap();
        summaries.sort_by(|a, b| a.key.name().cmp(b.key.name()));
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].key.name(), "docs");
        assert!(summaries[0].has_token);
        assert!(!summaries[1].has_token);

        let reopened = McpAuthStore::open(dir.path()).unwrap();
        assert!(reopened.get(&id).unwrap().is_some());

        let file = dir
            .path()
            .read_dir()
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|c| c.contains("access-token-value")))
            .collect::<Vec<_>>();
        assert_eq!(file.len(), 1);
        let mode = std::fs::metadata(&file[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        for entry in dir.path().read_dir().unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".tmp"), "leftover temp file {name}");
        }

        assert!(store.remove(&id).unwrap());
        assert!(!store.remove(&id).unwrap());
        assert!(store.get(&id).unwrap().is_none());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn store_debug_redacts_tokens() {
        let login = login("docs", Some("access-token-value"));
        let debug = format!("{login:?}");
        for secret in [
            "access-token-value",
            "refresh-token-value",
            "client-secret-value",
        ] {
            assert!(!debug.contains(secret), "{debug}");
        }
        assert!(debug.contains("client-1"));
    }
}
