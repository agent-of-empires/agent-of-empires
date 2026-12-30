use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use aoe_daemon_client::McpLoginUnusedReason;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::mcp_model::{load_global_mcp_servers, McpProvenance};
use super::project_mcp::{
    load_project_mcp_servers, load_standard_mcp_servers, ProjectMcpServer, ProjectMcpTransport,
};

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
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
        project_scope(project).map(|(scope, _)| scope)
    }

    pub fn hash(&self) -> &str {
        &self.0
    }

    pub fn label(&self) -> &str {
        &self.0[..12]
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

    pub fn project_hash(&self) -> Option<&str> {
        self.project.as_deref()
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

fn project_scope_root(project: &Path) -> PathBuf {
    crate::session::config::repo_config::repo_config_source_path(project)
}

pub fn project_scope(project: &Path) -> Result<(McpProjectScope, PathBuf), McpAuthKeyError> {
    let root = project_scope_root(project);
    let canonical = root
        .canonicalize()
        .map_err(|_| McpAuthKeyError::ProjectRootUnreadable)?;
    let hash = hex(&Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
    Ok((McpProjectScope(hash), root))
}

pub(super) fn hex(bytes: &[u8]) -> String {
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

/// Why an AoE-owned server definition cannot use an OAuth login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpLoginIneligible {
    Transport(&'static str),
    AuthorizationHeader(Vec<String>),
    Url(McpAuthKeyError),
}

impl McpLoginIneligible {
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::AuthorizationHeader(_) => "authorization_header",
            Self::Transport(_) => "unsupported_transport",
            Self::Url(McpAuthKeyError::UnsupportedScheme) => "unsupported_url_scheme",
            Self::Url(McpAuthKeyError::HasUserinfo) => "url_has_credentials",
            Self::Url(_) => "invalid_url",
        }
    }

    pub fn unused_reason(&self) -> McpLoginUnusedReason {
        match self {
            Self::AuthorizationHeader(_) => McpLoginUnusedReason::AuthorizationHeader,
            Self::Transport(_) => McpLoginUnusedReason::UnsupportedTransport,
            Self::Url(_) => McpLoginUnusedReason::InvalidUrl,
        }
    }
}

pub fn authorization_headers(headers: &BTreeMap<String, String>) -> Vec<String> {
    headers
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("authorization"))
        .cloned()
        .collect()
}

/// Single eligibility check shared by login start, runtime proxy injection, UI login actions,
/// and stored-login status reporting.
pub fn login_url(server: &ProjectMcpServer) -> Result<&str, McpLoginIneligible> {
    match &server.transport {
        ProjectMcpTransport::Stdio { .. } => Err(McpLoginIneligible::Transport("stdio")),
        ProjectMcpTransport::Sse { .. } => Err(McpLoginIneligible::Transport("sse")),
        ProjectMcpTransport::Http { url, headers } => {
            let auth_headers = authorization_headers(headers);
            if !auth_headers.is_empty() {
                return Err(McpLoginIneligible::AuthorizationHeader(auth_headers));
            }
            canonical_resource_url(url).map_err(McpLoginIneligible::Url)?;
            Ok(url.as_str())
        }
    }
}

/// Returns why a stored login is unused against the current server definitions in its source
/// file, or `None` when the definition still matches this login.
pub fn unused_reason_in(
    key: &McpAuthKey,
    source_servers: &[ProjectMcpServer],
) -> Option<McpLoginUnusedReason> {
    let Some(server) = source_servers.iter().find(|s| s.name == key.name()) else {
        return Some(McpLoginUnusedReason::ServerRemoved);
    };
    let url = match login_url(server) {
        Ok(url) => url,
        Err(reason) => return Some(reason.unused_reason()),
    };
    match canonical_resource_url(url) {
        Ok(canonical) if canonical == key.resource() => None,
        Ok(_) => Some(McpLoginUnusedReason::UrlChanged),
        Err(_) => Some(McpLoginUnusedReason::InvalidUrl),
    }
}

struct ProjectUsageState {
    servers: Vec<ProjectMcpServer>,
    trusted: Option<bool>,
}

/// Cached lookup of whether each stored login is currently unused by its source config file.
/// Unreadable configs or unregistered project roots return `None` rather than falsely flagging.
#[derive(Default)]
pub struct LoginUsageCheck {
    global: Option<Result<Vec<ProjectMcpServer>, ()>>,
    profiles: HashMap<String, Result<Vec<ProjectMcpServer>, ()>>,
    known_projects: HashMap<String, PathBuf>,
    restrict_to_known_projects: bool,
    projects_scanned: bool,
    project_states: HashMap<String, Result<ProjectUsageState, ()>>,
}

impl LoginUsageCheck {
    /// Scopes project-local checks to one already-resolved project root so filtered requests
    /// never scan or canonicalize unrelated registered projects.
    pub fn for_project(hash: String, root: PathBuf) -> Self {
        Self {
            known_projects: HashMap::from([(hash, root)]),
            restrict_to_known_projects: true,
            ..Self::default()
        }
    }

    pub fn resolve_projects_for(&mut self, wanted_hashes: &HashSet<&str>) {
        if self.restrict_to_known_projects
            || self.projects_scanned
            || wanted_hashes.is_empty()
            || wanted_hashes
                .iter()
                .all(|hash| self.known_projects.contains_key(*hash))
        {
            return;
        }
        let mut all = crate::session::projects::load_global().unwrap_or_default();
        for profile in crate::session::list_profiles().unwrap_or_default() {
            all.extend(crate::session::projects::load_profile(&profile).unwrap_or_default());
        }
        let mut seen_paths = HashSet::new();
        for project in all {
            if !seen_paths.insert(project.path.clone()) {
                continue;
            }
            if let Ok((scope, root)) = project_scope(Path::new(&project.path)) {
                self.known_projects
                    .entry(scope.hash().to_string())
                    .or_insert(root);
                if wanted_hashes
                    .iter()
                    .all(|hash| self.known_projects.contains_key(*hash))
                {
                    return;
                }
            }
        }
        self.projects_scanned = true;
    }

    pub fn unused_reason(&mut self, key: &McpAuthKey) -> Option<McpLoginUnusedReason> {
        let provenance = key.provenance();
        if provenance == "global" {
            let loaded = self.global.get_or_insert_with(|| {
                crate::session::get_app_dir()
                    .and_then(|dir| load_global_mcp_servers(&dir))
                    .map_err(|_| ())
            });
            return unused_reason_in(key, loaded.as_deref().ok()?);
        }
        if let Some(profile) = provenance.strip_prefix("profile:") {
            if !profile.is_empty() && crate::session::validate_profile_name(profile).is_err() {
                return None;
            }
            let loaded = self.profiles.entry(profile.to_string()).or_insert_with(|| {
                crate::session::get_profile_dir_path(profile)
                    .and_then(|dir| load_standard_mcp_servers(&dir.join("mcp.json")))
                    .map_err(|_| ())
            });
            return unused_reason_in(key, loaded.as_deref().ok()?);
        }
        if provenance == "project-local" {
            let hash = key.project_hash()?;
            if !self.known_projects.contains_key(hash) {
                let wanted = HashSet::from([hash]);
                self.resolve_projects_for(&wanted);
            }
            let root = self.known_projects.get(hash)?.clone();
            let state = self
                .project_states
                .entry(hash.to_string())
                .or_insert_with(|| {
                    let servers = load_project_mcp_servers(&root).map_err(|_| ())?;
                    let trusted = if servers.is_empty() {
                        Some(true)
                    } else {
                        let fp = super::project_mcp::fingerprint(&servers);
                        crate::session::config::repo_config::is_repo_trusted(&root, None, Some(&fp))
                            .ok()
                    };
                    Ok(ProjectUsageState { servers, trusted })
                });
            let state = state.as_ref().ok()?;
            if let Some(reason) = unused_reason_in(key, &state.servers) {
                return Some(reason);
            }
            if state.trusted == Some(false) {
                return Some(McpLoginUnusedReason::ProjectConfigUntrusted);
            }
            return None;
        }
        None
    }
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
    fn login_url_and_unused_reason_share_eligibility_rules() {
        let url = "https://example.com/mcp";
        let stored = key(&McpProvenance::Global, "docs", url);
        let http = |name: &str, u: &str, headers: &[(&str, &str)]| ProjectMcpServer {
            name: name.into(),
            transport: ProjectMcpTransport::Http {
                url: u.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
        };
        let eligible = http("docs", "HTTPS://Example.com:443/mcp/", &[("X-Tenant", "a")]);
        assert_eq!(login_url(&eligible), Ok("HTTPS://Example.com:443/mcp/"));
        assert_eq!(unused_reason_in(&stored, &[eligible]), None);
        assert_eq!(
            unused_reason_in(&stored, &[http("other", url, &[])]),
            Some(McpLoginUnusedReason::ServerRemoved)
        );
        assert_eq!(
            unused_reason_in(&stored, &[http("docs", "https://example.com/v2", &[])]),
            Some(McpLoginUnusedReason::UrlChanged)
        );

        let ineligible_cases = [
            (
                http(
                    "docs",
                    url,
                    &[("authorization", "Bearer a"), ("Authorization", "Bearer b")],
                ),
                McpLoginIneligible::AuthorizationHeader(vec![
                    "Authorization".into(),
                    "authorization".into(),
                ]),
                McpLoginUnusedReason::AuthorizationHeader,
            ),
            (
                ProjectMcpServer {
                    name: "docs".into(),
                    transport: ProjectMcpTransport::Stdio {
                        command: "mcp".into(),
                        args: Vec::new(),
                        env: BTreeMap::new(),
                    },
                },
                McpLoginIneligible::Transport("stdio"),
                McpLoginUnusedReason::UnsupportedTransport,
            ),
            (
                ProjectMcpServer {
                    name: "docs".into(),
                    transport: ProjectMcpTransport::Sse {
                        url: url.into(),
                        headers: BTreeMap::new(),
                    },
                },
                McpLoginIneligible::Transport("sse"),
                McpLoginUnusedReason::UnsupportedTransport,
            ),
            (
                http("docs", "ftp://example.com/mcp", &[]),
                McpLoginIneligible::Url(McpAuthKeyError::UnsupportedScheme),
                McpLoginUnusedReason::InvalidUrl,
            ),
            (
                http("docs", "https://user:pw@example.com/mcp", &[]),
                McpLoginIneligible::Url(McpAuthKeyError::HasUserinfo),
                McpLoginUnusedReason::InvalidUrl,
            ),
        ];
        for (server, want_err, want_unused) in ineligible_cases {
            assert_eq!(login_url(&server), Err(want_err));
            assert_eq!(unused_reason_in(&stored, &[server]), Some(want_unused));
        }
    }

    #[test]
    #[serial_test::serial]
    fn project_usage_check_reuses_root_tracks_trust_and_rejects_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", dir.path().to_path_buf()),
            ("HOME", dir.path().to_path_buf()),
            ("USERPROFILE", dir.path().to_path_buf()),
        ]);
        let (repo_a, repo_b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        let url = "https://example.com/mcp";
        let write_mcp =
            |v: serde_json::Value| std::fs::write(repo_a.join(".mcp.json"), v.to_string()).unwrap();
        write_mcp(serde_json::json!({ "mcpServers": { "docs": { "type": "http", "url": url } } }));
        let fp =
            super::super::project_mcp::fingerprint(&load_project_mcp_servers(&repo_a).unwrap());
        crate::session::config::repo_config::trust_repo(&repo_a, None, Some(&fp)).unwrap();

        let (scope_a, root_a) = project_scope(&repo_a).unwrap();
        let key_a =
            McpAuthKey::new(&McpProvenance::ProjectLocal, Some(&repo_a), "docs", url).unwrap();
        let key_b =
            McpAuthKey::new(&McpProvenance::ProjectLocal, Some(&repo_b), "docs", url).unwrap();

        // Reuses root_a without repo_a registered; does not scan unrelated roots.
        let mut usage = LoginUsageCheck::for_project(scope_a.hash().to_string(), root_a.clone());
        assert_eq!(usage.unused_reason(&key_a), None);
        assert_eq!(usage.unused_reason(&key_b), None);

        // Editing another entry invalidates trust while leaving "docs" unchanged.
        write_mcp(serde_json::json!({
            "mcpServers": { "docs": { "type": "http", "url": url }, "extra": { "command": "x" } }
        }));
        let mut untrusted =
            LoginUsageCheck::for_project(scope_a.hash().to_string(), root_a.clone());
        assert_eq!(
            untrusted.unused_reason(&key_a),
            Some(McpLoginUnusedReason::ProjectConfigUntrusted)
        );

        #[cfg(unix)]
        {
            let fifo = repo_a.join(".mcp.json");
            std::fs::remove_file(&fifo).unwrap();
            let cpath = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            assert!(load_project_mcp_servers(&root_a).is_err());
            assert_eq!(
                LoginUsageCheck::for_project(scope_a.hash().to_string(), root_a)
                    .unused_reason(&key_a),
                None
            );
        }
    }
}
