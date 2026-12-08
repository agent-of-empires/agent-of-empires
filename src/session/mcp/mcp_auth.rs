use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::mcp_model::McpProvenance;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum McpAuthKeyError {
    #[error("unsupported scheme in MCP server URL")]
    UnsupportedScheme,
    #[error("MCP server URL must not contain credentials")]
    HasUserinfo,
    #[error("invalid MCP server URL")]
    Invalid,
    #[error("a project-local MCP server needs its project")]
    ProjectRequired,
    #[error("only a project-local MCP server belongs to a project")]
    ProjectNotAllowed,
    #[error("the project root cannot be read")]
    ProjectRootUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct McpAuthKeyId(String);

impl McpAuthKeyId {
    pub fn parse(raw: &str) -> Option<McpAuthKeyId> {
        (raw.len() == 64
            && raw
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| McpAuthKeyId(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpAuthKey {
    provenance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    name: String,
    resource: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpProjectScope(String);

impl McpProjectScope {
    pub fn of(project: &Path) -> Result<Self, McpAuthKeyError> {
        project_hash(project).map(Self)
    }
}

impl McpAuthKey {
    pub fn new(
        provenance: &McpProvenance,
        project: Option<&Path>,
        name: &str,
        url: &str,
    ) -> Result<McpAuthKey, McpAuthKeyError> {
        let scope = match (provenance, project) {
            (McpProvenance::ProjectLocal, Some(root)) => Some(McpProjectScope::of(root)?),
            (_, Some(_)) => return Err(McpAuthKeyError::ProjectNotAllowed),
            (_, None) => None,
        };
        Self::scoped(provenance, scope.as_ref(), name, url)
    }

    pub fn scoped(
        provenance: &McpProvenance,
        project: Option<&McpProjectScope>,
        name: &str,
        url: &str,
    ) -> Result<McpAuthKey, McpAuthKeyError> {
        let project = match (provenance, project) {
            (McpProvenance::ProjectLocal, Some(scope)) => Some(scope.0.clone()),
            (McpProvenance::ProjectLocal, None) => return Err(McpAuthKeyError::ProjectRequired),
            (_, Some(_)) => return Err(McpAuthKeyError::ProjectNotAllowed),
            (_, None) => None,
        };
        Ok(McpAuthKey {
            provenance: provenance.label(),
            project,
            name: name.to_string(),
            resource: canonical_resource_url(url)?,
        })
    }

    pub fn provenance(&self) -> &str {
        &self.provenance
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn resource(&self) -> &str {
        &self.resource
    }

    pub fn login_command(&self) -> String {
        let mut command = format!("aoe mcp login {}", self.name);
        if let Some(profile) = self.provenance.strip_prefix("profile:") {
            command.push_str(&format!(" -p {profile}"));
        }
        if self.project.is_some() {
            command.push_str(" --project <project>");
        }
        command
    }

    pub fn project_label(&self) -> Option<&str> {
        self.project
            .as_deref()
            .and_then(|project| project.get(..12))
    }

    pub fn id(&self) -> McpAuthKeyId {
        let mut hasher = Sha256::new();
        for part in [&self.provenance, &self.name, &self.resource]
            .into_iter()
            .chain(&self.project)
        {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        McpAuthKeyId(hex(&hasher.finalize()))
    }
}

fn project_scope_root(project: &Path) -> std::path::PathBuf {
    crate::session::config::repo_config::repo_config_source_path(project)
}

fn project_hash(project: &Path) -> Result<String, McpAuthKeyError> {
    let root = project_scope_root(project)
        .canonicalize()
        .map_err(|_| McpAuthKeyError::ProjectRootUnreadable)?;
    Ok(hex(&Sha256::digest(root.as_os_str().as_encoded_bytes())))
}

pub fn project_label_of(root: &Path) -> Result<String, McpAuthKeyError> {
    project_hash(root).map(|hash| hash[..12].to_string())
}

fn hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub fn canonical_resource_url(url: &str) -> Result<String, McpAuthKeyError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| McpAuthKeyError::Invalid)?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(McpAuthKeyError::UnsupportedScheme);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpAuthKeyError::HasUserinfo);
    }
    let host = parsed.host_str().ok_or(McpAuthKeyError::Invalid)?;
    let mut out = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(parsed.path().trim_end_matches('/'));
    if let Some(query) = parsed.query() {
        out.push('?');
        out.push_str(query);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(provenance: &McpProvenance, name: &str, url: &str) -> McpAuthKey {
        McpAuthKey::new(provenance, None, name, url).unwrap()
    }

    #[test]
    fn project_local_keys_are_scoped_to_the_canonical_project_root() {
        let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let url = "https://example.com/mcp";
        let local = |root: &std::path::Path| {
            McpAuthKey::new(&McpProvenance::ProjectLocal, Some(root), "docs", url).unwrap()
        };
        let first = local(roots[0].path());
        assert_eq!(first.id(), local(&roots[0].path().join(".")).id());
        assert_ne!(first.id(), local(roots[1].path()).id());
        assert_ne!(first.id(), key(&McpProvenance::Global, "docs", url).id());
        let label = first.project_label().unwrap();
        assert_eq!(label.len(), 12);
        assert_ne!(Some(label), local(roots[1].path()).project_label());
        assert_eq!(
            key(&McpProvenance::Global, "docs", url).project_label(),
            None
        );
        let profile = McpProvenance::Profile {
            name: "work".to_string(),
        };
        for (key, command) in [
            (
                key(&McpProvenance::Global, "docs", url),
                "aoe mcp login docs",
            ),
            (key(&profile, "docs", url), "aoe mcp login docs -p work"),
            (first.clone(), "aoe mcp login docs --project <project>"),
        ] {
            assert_eq!(key.login_command(), command);
        }
        let stored = serde_json::to_string(&first).unwrap();
        for root in &roots {
            let path = root.path().to_string_lossy();
            assert!(!stored.contains(path.as_ref()), "{stored}");
            assert!(!format!("{first:?}").contains(path.as_ref()));
        }
    }

    #[test]
    fn a_worktree_shares_its_main_repository_project_scope() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let worktree = dir.path().join("wt");
        repo.worktree("wt", &worktree, None).unwrap();
        let local = |root: &std::path::Path| {
            McpAuthKey::new(
                &McpProvenance::ProjectLocal,
                Some(root),
                "docs",
                "https://example.com/mcp",
            )
            .unwrap()
        };
        assert_eq!(local(&main).id(), local(&worktree).id());
        assert_eq!(
            project_label_of(&worktree).unwrap(),
            project_label_of(&main).unwrap()
        );
    }

    #[test]
    fn project_scope_must_match_the_provenance() {
        let root = tempfile::tempdir().unwrap();
        let url = "https://example.com/mcp";
        assert_eq!(
            McpAuthKey::new(&McpProvenance::ProjectLocal, None, "docs", url),
            Err(McpAuthKeyError::ProjectRequired)
        );
        assert_eq!(
            McpAuthKey::new(&McpProvenance::Global, Some(root.path()), "docs", url),
            Err(McpAuthKeyError::ProjectNotAllowed)
        );
        assert_eq!(
            McpAuthKey::new(
                &McpProvenance::ProjectLocal,
                Some(&root.path().join("missing")),
                "docs",
                url
            ),
            Err(McpAuthKeyError::ProjectRootUnreadable)
        );
    }

    #[test]
    fn canonical_resource_url_table() {
        let same = [
            "HTTPS://Example.com:443/mcp/",
            "https://example.com/mcp",
            "https://example.com:443/mcp",
        ];
        let canonical = canonical_resource_url(same[1]).unwrap();
        for url in same {
            assert_eq!(canonical_resource_url(url).unwrap(), canonical, "{url}");
        }
        assert_eq!(
            canonical_resource_url("http://Example.com:80/a#frag").unwrap(),
            "http://example.com/a"
        );
        assert_eq!(
            canonical_resource_url("https://example.com:8443/a?x=1").unwrap(),
            "https://example.com:8443/a?x=1"
        );
        assert_eq!(
            canonical_resource_url("https://example.com/a/../mcp").unwrap(),
            canonical
        );
        assert_eq!(
            canonical_resource_url("https://b\u{fc}cher.example/mcp").unwrap(),
            canonical_resource_url("https://xn--bcher-kva.example/mcp").unwrap()
        );
        for other in [
            "https://example.com/mcp2",
            "http://example.com/mcp",
            "https://other.com/mcp",
        ] {
            assert_ne!(canonical_resource_url(other).unwrap(), canonical, "{other}");
        }
        assert_eq!(
            canonical_resource_url("ftp://example.com/mcp"),
            Err(McpAuthKeyError::UnsupportedScheme)
        );
        assert_eq!(
            canonical_resource_url("https://user:pw@example.com/mcp"),
            Err(McpAuthKeyError::HasUserinfo)
        );
        assert_eq!(
            canonical_resource_url("not a url"),
            Err(McpAuthKeyError::Invalid)
        );
    }

    #[test]
    fn key_id_differs_by_provenance_name_and_url() {
        let url = "https://example.com/mcp";
        let base = key(&McpProvenance::Global, "docs", url).id();
        assert_eq!(base, key(&McpProvenance::Global, "docs", url).id());
        let profile = McpProvenance::Profile {
            name: "work".to_string(),
        };
        assert_ne!(base, key(&profile, "docs", url).id());
        assert_ne!(base, key(&McpProvenance::Global, "other", url).id());
        assert_ne!(
            base,
            key(&McpProvenance::Global, "docs", "https://example.com/other").id()
        );
        assert_ne!(
            key(&McpProvenance::Global, "ab", url).id(),
            key(&McpProvenance::Global, "a", url).id()
        );
    }

    #[test]
    fn key_id_does_not_contain_the_url() {
        let id = key(&McpProvenance::Global, "docs", "https://example.com/mcp").id();
        assert_eq!(id.as_str().len(), 64);
        assert!(id.as_str().chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!id.as_str().contains("example"));
    }
}
