use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use tracing::warn;

use crate::acp::mcp_rewrite::McpCredentialVar;
use crate::session::mcp::daemon_endpoint::{NoRoute, PluginRoute};
use crate::session::mcp::mcp_auth::{McpAuthKey, McpAuthKeyId, McpProjectScope};
use crate::session::mcp::mcp_auth_store::McpAuthStore;
use crate::session::mcp::mcp_model::{McpProvenance, ResolvedMcpServer};
use crate::session::mcp::plugin_socket as socket;
use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};
use crate::session::mcp::session_credential::McpSessionSecret;

pub(crate) fn forwards_server_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-")
        && !name.starts_with("x-aoe-")
        && !name.starts_with("x-forwarded-")
        && name != "x-real-ip"
}

#[derive(Default)]
pub struct OAuthLogins {
    ids: BTreeSet<McpAuthKeyId>,
    project: Option<McpProjectScope>,
    keyed_as: HashMap<String, McpProvenance>,
}

impl OAuthLogins {
    pub fn load(store: &McpAuthStore, project_config: &Path) -> Self {
        let ids: BTreeSet<McpAuthKeyId> = match store.list() {
            Ok(logins) => logins.into_iter().map(|login| login.id).collect(),
            Err(error) => {
                warn!(
                    target: "acp.mcp",
                    error = format!("{error:#}"),
                    "reading MCP logins failed; forwarding servers without them"
                );
                return Self::default();
            }
        };
        let project = if ids.is_empty() {
            None
        } else {
            McpProjectScope::of(project_config).ok()
        };
        Self {
            ids,
            project,
            keyed_as: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn matches_any(&self, servers: &[ResolvedMcpServer]) -> bool {
        !self.is_empty()
            && servers
                .iter()
                .any(|server| self.login_for(server, &server.provenance).is_some())
    }

    pub fn key_as(&mut self, name: &str, provenance: McpProvenance) {
        self.keyed_as.insert(name.to_string(), provenance);
    }

    fn login_for(
        &self,
        server: &ResolvedMcpServer,
        provenance: &McpProvenance,
    ) -> Option<McpAuthKeyId> {
        let url = match &server.def.transport {
            ProjectMcpTransport::Http { url, headers }
                if !headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("authorization")) =>
            {
                url
            }
            _ => return None,
        };
        let project = match provenance {
            McpProvenance::ProjectLocal => Some(self.project.as_ref()?),
            McpProvenance::Plugin { .. }
            | McpProvenance::KeptOnRemoval { .. }
            | McpProvenance::AgentNative { .. } => return None,
            McpProvenance::Global | McpProvenance::Profile { .. } => None,
        };
        let id = McpAuthKey::scoped(provenance, project, &server.def.name, url)
            .ok()?
            .id();
        self.ids.contains(&id).then_some(id)
    }
}

#[derive(Clone, Copy)]
pub struct ProxyRoute<'a> {
    pub route: PluginRoute<'a>,
    pub secret: &'a McpSessionSecret,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unrouted {
    Host,
    Sandbox(NoRoute),
}

#[derive(Default)]
pub struct InjectedOAuth {
    pub servers: Vec<ResolvedMcpServer>,
    pub credentials: Vec<McpCredentialVar>,
    pub skipped: Vec<String>,
    pub unrouted: Vec<String>,
    pub dropped: Vec<String>,
    pub headers_dropped: Vec<String>,
}

fn unforwarded_headers(def: &ProjectMcpServer) -> Vec<String> {
    match &def.transport {
        ProjectMcpTransport::Http { headers, .. } => headers
            .keys()
            .filter(|name| !forwards_server_header(name))
            .cloned()
            .collect(),
        ProjectMcpTransport::Sse { .. } | ProjectMcpTransport::Stdio { .. } => Vec::new(),
    }
}

pub fn inject_oauth_proxies(
    servers: Vec<ResolvedMcpServer>,
    logins: &OAuthLogins,
    route: Result<ProxyRoute<'_>, Unrouted>,
    session_id: &str,
    agent_expands_vars: bool,
) -> InjectedOAuth {
    let mut out = InjectedOAuth::default();
    if logins.is_empty() {
        out.servers = servers;
        return out;
    }
    for server in servers {
        let provenance = logins
            .keyed_as
            .get(&server.def.name)
            .unwrap_or(&server.provenance);
        let Some(id) = logins.login_for(&server, provenance) else {
            out.servers.push(server);
            continue;
        };
        if !agent_expands_vars {
            out.skipped.push(server.def.name.clone());
            out.servers.push(server);
            continue;
        }
        let route = match route {
            Ok(route) => route,
            Err(Unrouted::Host) => {
                out.unrouted.push(server.def.name.clone());
                out.servers.push(server);
                continue;
            }
            Err(Unrouted::Sandbox(_)) => {
                out.dropped.push(server.def.name);
                continue;
            }
        };
        let removed = unforwarded_headers(&server.def);
        if !removed.is_empty() {
            let names: Vec<String> = removed
                .iter()
                .map(|name| name.chars().filter(|c| !c.is_control()).collect())
                .collect();
            out.headers_dropped
                .push(format!("{} ({})", server.def.name, names.join(", ")));
        }
        let (def, credential) = proxy_entry(server.def, &id, route, session_id);
        out.credentials.push(credential);
        out.servers.push(ResolvedMcpServer { def, ..server });
    }
    out
}

fn proxy_entry(
    def: ProjectMcpServer,
    id: &McpAuthKeyId,
    route: ProxyRoute<'_>,
    session_id: &str,
) -> (ProjectMcpServer, McpCredentialVar) {
    let value = route.secret.oauth_proxy_credential_for(session_id, id);
    let name = crate::plugin::mcp_serve::credential_var_name(&value);
    let reference = format!("${{{name}}}");
    let mut own: BTreeMap<String, String> = match &def.transport {
        ProjectMcpTransport::Http { headers, .. } => headers
            .iter()
            .filter(|(name, _)| forwards_server_header(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        ProjectMcpTransport::Sse { .. } | ProjectMcpTransport::Stdio { .. } => BTreeMap::new(),
    };
    let transport = match route.route {
        PluginRoute::Socket => {
            let mut env: BTreeMap<String, String> = [
                (socket::TOKEN_ENV.to_string(), reference),
                (socket::SESSION_ENV.to_string(), session_id.to_string()),
            ]
            .into();
            if !own.is_empty() {
                env.insert(
                    socket::HEADERS_ENV.to_string(),
                    serde_json::Value::from_iter(own).to_string(),
                );
            }
            ProjectMcpTransport::Stdio {
                command: "node".to_string(),
                args: vec![
                    socket::container_forwarder(),
                    socket::container_socket(),
                    socket::OAUTH_ROUTE_ARG.to_string(),
                    id.as_str().to_string(),
                ],
                env,
            }
        }
        PluginRoute::Http(base_url) => {
            let url = format!("{base_url}/mcp/oauth/{}", id.as_str());
            own.insert("Authorization".to_string(), format!("Bearer {reference}"));
            own.insert("X-AoE-Session".to_string(), session_id.to_string());
            ProjectMcpTransport::Http { url, headers: own }
        }
    };
    let credential = McpCredentialVar {
        name,
        value,
        owner: def.name.clone(),
        expected: transport.clone(),
    };
    (
        ProjectMcpServer {
            name: def.name,
            transport,
        },
        credential,
    )
}

const LISTED_NAMES: usize = 8;
const MAX_LISTED_NAME: usize = 64;

fn name_list(names: &[String]) -> String {
    let mut listed: Vec<String> = names
        .iter()
        .take(LISTED_NAMES)
        .map(|name| match name.char_indices().nth(MAX_LISTED_NAME) {
            Some((end, _)) => format!("{}…", &name[..end]),
            None => name.clone(),
        })
        .collect();
    if names.len() > LISTED_NAMES {
        listed.push(format!("and {} more", names.len() - LISTED_NAMES));
    }
    listed.join(", ")
}

pub fn headers_dropped_notice(entries: &[String]) -> Option<String> {
    (!entries.is_empty()).then(|| {
        format!(
            "Once an MCP server is logged in, only its X- headers reach it; these configured headers are not sent: {}.",
            name_list(entries)
        )
    })
}

pub fn skipped_notice(names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| {
        format!(
            "These MCP servers are not logged in for this session's agent, which cannot expand MCP credential references, so they are forwarded as configured, without the aoe login: {}.",
            name_list(names)
        )
    })
}

pub fn unrouted_notice(names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| {
        format!(
            "The daemon serves no MCP login proxy this session can reach, so these MCP servers are forwarded as configured, without the aoe login: {}. The proxy needs the daemon's MCP session secret to load (see the daemon log) and a daemon address the session may use.",
            name_list(names)
        )
    })
}

pub fn dropped_notice(names: &[String], cause: NoRoute) -> Option<String> {
    const FALLBACK: &str = " The sandbox HTTP address, the fallback, is unavailable: it needs a wildcard bind, host.containers.internal in the allowed hosts and plaintext remote access enabled.";
    let (why, fallback) = match cause {
        NoRoute::Endpoint => ("The daemon serves no MCP login proxy: its MCP session secret did not load (see the daemon log), or it has no TCP listener or runs in CityHall mode.", ""),
        NoRoute::Platform => ("The daemon's MCP socket exists on Linux only.", FALLBACK),
        NoRoute::Socket => ("The daemon's MCP socket did not start (see the daemon log).", FALLBACK),
        NoRoute::Mount => ("The sandbox container was created without the daemon's MCP socket mount; recreate the container.", FALLBACK),
        NoRoute::Kernel => ("The sandbox runs in a VM-backed container runtime, which cannot reach the daemon's MCP socket.", FALLBACK),
        NoRoute::Probe => ("AoE could not check whether the sandbox container can reach the daemon's MCP socket.", FALLBACK),
        NoRoute::Access => ("The sandbox user cannot open the daemon's MCP socket; run the sandbox as the daemon's user.", FALLBACK),
        NoRoute::Node => ("The sandbox image has no node executable, which the MCP socket forwarder needs.", FALLBACK),
        NoRoute::Host => ("The daemon rejects this session's address.", ""),
    };
    (!names.is_empty()).then(|| {
        format!(
            "This sandboxed session cannot reach the daemon's MCP login proxy, so these logged-in MCP servers are not forwarded to it: {}. {why}{fallback}",
            name_list(names)
        )
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use crate::session::mcp::mcp_auth::McpAuthKey;
    use crate::session::mcp::mcp_auth_store::{
        AuthServerMetadata, ClientRegistration, McpAuthStore, StoredLogin, TokenSet,
    };

    pub(crate) const ACCESS_TOKEN: &str = "upstream-access-token-value";

    pub(crate) fn log_in(store_dir: &Path, key: McpAuthKey) {
        let resource = key.resource().to_string();
        McpAuthStore::open(store_dir)
            .unwrap()
            .put(StoredLogin {
                key,
                resource,
                client: ClientRegistration {
                    client_id: "client-1".into(),
                    client_secret: None,
                    secret_in_body: false,
                    redirect_uri: "http://127.0.0.1:1/callback".into(),
                },
                auth_server: AuthServerMetadata {
                    issuer: "https://auth.example.com".into(),
                    authorization_endpoint: "https://auth.example.com/authorize".into(),
                    token_endpoint: "https://auth.example.com/token".into(),
                    registration_endpoint: None,
                    revocation_endpoint: None,
                },
                scopes: Vec::new(),
                token: Some(TokenSet {
                    access_token: ACCESS_TOKEN.into(),
                    expires_at: None,
                    issued_at: None,
                    refresh_token: None,
                }),
                needs_login: false,
            })
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::session::mcp::mcp_auth::McpAuthKey;
    use crate::session::mcp::mcp_model::McpProvenance;
    use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};

    const BASE: &str = "http://127.0.0.1:4321";
    const SESSION: &str = "sess-o";
    const URL: &str = "https://example.com/mcp";

    struct Fixture {
        dir: tempfile::TempDir,
        secret: McpSessionSecret,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let secret =
                McpSessionSecret::load_or_generate(&dir.path().join("mcp_session_secret")).unwrap();
            Self { dir, secret }
        }

        fn store(&self) -> McpAuthStore {
            McpAuthStore::open(&self.dir.path().join("app")).unwrap()
        }

        fn log_in(&self, provenance: &McpProvenance, project: Option<&Path>, url: &str) {
            log_in(
                &self.dir.path().join("app"),
                McpAuthKey::new(provenance, project, "docs", url).unwrap(),
            );
        }

        fn logins(&self, project_config: &Path) -> OAuthLogins {
            OAuthLogins::load(&self.store(), project_config)
        }

        fn route(&self) -> Result<ProxyRoute<'_>, Unrouted> {
            Ok(ProxyRoute {
                route: PluginRoute::Http(BASE),
                secret: &self.secret,
            })
        }

        fn inject(&self, servers: Vec<ResolvedMcpServer>, expands: bool) -> InjectedOAuth {
            let logins = self.logins(self.dir.path());
            inject_oauth_proxies(servers, &logins, self.route(), SESSION, expands)
        }
    }

    fn http(name: &str, url: &str, headers: &[(&str, &str)]) -> ProjectMcpServer {
        ProjectMcpServer {
            name: name.into(),
            transport: ProjectMcpTransport::Http {
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
        }
    }

    fn resolved(provenance: McpProvenance, def: ProjectMcpServer) -> ResolvedMcpServer {
        ResolvedMcpServer {
            provenance,
            def,
            shadowed: Vec::new(),
        }
    }

    fn proxied_id(server: &ResolvedMcpServer) -> Option<&str> {
        match &server.def.transport {
            ProjectMcpTransport::Http { url, .. } => {
                url.strip_prefix(&format!("{BASE}/mcp/oauth/"))
            }
            ProjectMcpTransport::Sse { .. } | ProjectMcpTransport::Stdio { .. } => None,
        }
    }

    #[test]
    fn logged_in_server_becomes_a_proxy_entry() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let id = McpAuthKey::new(&McpProvenance::Global, None, "docs", URL)
            .unwrap()
            .id();
        let credential = fixture.secret.oauth_proxy_credential_for(SESSION, &id);

        let out = fixture.inject(
            vec![resolved(McpProvenance::Global, http("docs", URL, &[]))],
            true,
        );

        let [var] = out.credentials.as_slice() else {
            panic!("one credential per proxied entry: {:?}", out.credentials);
        };
        assert_eq!(var.value, credential);
        assert!(var
            .name
            .starts_with(crate::plugin::mcp_serve::CREDENTIAL_VAR_PREFIX));
        let want = ProjectMcpTransport::Http {
            url: format!("{BASE}/mcp/oauth/{}", id.as_str()),
            headers: [
                (
                    "Authorization".to_string(),
                    format!("Bearer {}", var.reference()),
                ),
                ("X-AoE-Session".to_string(), SESSION.to_string()),
            ]
            .into(),
        };
        let [server] = out.servers.as_slice() else {
            panic!("the entry is replaced, not added");
        };
        assert_eq!(server.def.name, "docs");
        assert_eq!(server.def.transport, want);
        assert_eq!(server.provenance, McpProvenance::Global);
        assert!(var.owns("docs", &want));
        assert!(out.skipped.is_empty() && out.unrouted.is_empty());
        let text = format!("{:?}", server.def);
        for secret in [credential.as_str(), ACCESS_TOKEN, URL] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn the_servers_own_x_headers_ride_on_the_proxy_entry() {
        use crate::session::mcp::plugin_socket::HEADERS_ENV;

        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let entry = || {
            resolved(
                McpProvenance::Global,
                http(
                    "docs",
                    URL,
                    &[
                        ("X-Tenant", "acme"),
                        ("X-MCP-Toolsets", "${TOOLSETS}"),
                        ("X-AoE-Session", "forged"),
                        ("X-Forwarded-For", "1.2.3.4"),
                        ("Cookie", "c=1"),
                    ],
                ),
            )
        };
        let logins = fixture.logins(fixture.dir.path());
        let inject = |route| {
            let route = Ok(ProxyRoute {
                route,
                secret: &fixture.secret,
            });
            inject_oauth_proxies(vec![entry()], &logins, route, SESSION, true)
        };

        let out = inject(PluginRoute::Http(BASE));
        let ProjectMcpTransport::Http { headers, .. } = &out.servers[0].def.transport else {
            panic!("http entry");
        };
        assert_eq!(headers["X-Tenant"], "acme");
        assert_eq!(headers["X-MCP-Toolsets"], "${TOOLSETS}");
        assert_eq!(headers["X-AoE-Session"], SESSION);
        assert!(headers["Authorization"].starts_with("Bearer ${"));
        assert!(!headers.contains_key("X-Forwarded-For"));
        assert!(!headers.contains_key("Cookie"));

        let out = inject(PluginRoute::Socket);
        let ProjectMcpTransport::Stdio { env, args, .. } = &out.servers[0].def.transport else {
            panic!("forwarder entry");
        };
        let carried: serde_json::Value = serde_json::from_str(&env[HEADERS_ENV]).unwrap();
        assert_eq!(
            carried,
            serde_json::json!({ "X-Tenant": "acme", "X-MCP-Toolsets": "${TOOLSETS}" })
        );
        assert!(!args.iter().any(|arg| arg.contains("acme")), "{args:?}");
    }

    #[test]
    fn explicit_authorization_header_is_left_alone() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        for header in ["Authorization", "authorization", "AUTHORIZATION"] {
            let entry = resolved(
                McpProvenance::Global,
                http("docs", URL, &[(header, "Bearer static")]),
            );
            for expands in [true, false] {
                let out = fixture.inject(vec![entry.clone()], expands);
                assert_eq!(out.servers.len(), 1, "{header}");
                assert_eq!(out.servers[0].def, entry.def, "{header}");
                assert!(out.credentials.is_empty(), "{header}");
                assert!(out.skipped.is_empty(), "{header}: no notification");
            }
        }
    }

    #[test]
    fn entry_url_variants_share_one_login() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let id = McpAuthKey::new(&McpProvenance::Global, None, "docs", URL)
            .unwrap()
            .id();
        for variant in [
            URL,
            "https://example.com/mcp/",
            "https://example.com:443/mcp",
            "HTTPS://Example.COM/mcp",
            "https://EXAMPLE.com:443/mcp/",
        ] {
            let out = fixture.inject(
                vec![resolved(McpProvenance::Global, http("docs", variant, &[]))],
                true,
            );
            assert_eq!(proxied_id(&out.servers[0]), Some(id.as_str()), "{variant}");
        }
        for other in [
            "https://example.com/mcp2",
            "https://example.com/other/mcp",
            "https://other.example.com/mcp",
            "http://example.com/mcp",
            "https://example.com:8443/mcp",
        ] {
            let out = fixture.inject(
                vec![resolved(McpProvenance::Global, http("docs", other, &[]))],
                true,
            );
            assert_eq!(proxied_id(&out.servers[0]), None, "{other}");
            assert!(out.credentials.is_empty(), "{other}");
        }
    }

    #[test]
    fn headers_that_stop_reaching_a_logged_in_server_are_named_without_values() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let out = fixture.inject(
            vec![resolved(
                McpProvenance::Global,
                http(
                    "docs",
                    URL,
                    &[
                        ("X-Tenant", "acme"),
                        ("Accept-Language", "secret-value"),
                        ("Cookie", "secret-cookie"),
                    ],
                ),
            )],
            true,
        );
        assert_eq!(out.headers_dropped, ["docs (Accept-Language, Cookie)"]);
        let notice = headers_dropped_notice(&out.headers_dropped).unwrap();
        assert!(notice.contains("Accept-Language, Cookie"), "{notice}");
        assert!(!notice.contains("secret"), "{notice}");
        assert!(!notice.contains("X-Tenant"), "{notice}");
        assert!(headers_dropped_notice(&[]).is_none());

        let kept = fixture.inject(
            vec![resolved(
                McpProvenance::Global,
                http("docs", URL, &[("X-Tenant", "acme")]),
            )],
            true,
        );
        assert!(kept.headers_dropped.is_empty());
    }

    #[test]
    fn login_is_bound_to_name_and_provenance() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        for entry in [
            resolved(McpProvenance::Global, http("other", URL, &[])),
            resolved(
                McpProvenance::Profile {
                    name: "work".into(),
                },
                http("docs", URL, &[]),
            ),
            resolved(
                McpProvenance::Plugin {
                    plugin_id: "acme.a".into(),
                },
                http("docs", URL, &[]),
            ),
        ] {
            let out = fixture.inject(vec![entry.clone()], true);
            assert_eq!(out.servers[0].def, entry.def, "{:?}", entry.provenance);
        }
    }

    #[test]
    fn non_expanding_agent_gets_the_entry_as_configured_with_a_notification() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let entries = vec![
            resolved(
                McpProvenance::Global,
                http("docs", URL, &[("X-Tenant", "acme")]),
            ),
            resolved(McpProvenance::Global, http("plain", URL, &[])),
        ];
        let out = fixture.inject(entries.clone(), false);
        let defs: Vec<_> = out.servers.iter().map(|s| &s.def).collect();
        assert_eq!(defs, entries.iter().map(|s| &s.def).collect::<Vec<_>>());
        assert_eq!(out.skipped, ["docs"]);
        assert!(out.credentials.is_empty());
        let notice = skipped_notice(&out.skipped).expect("one notice for the launch");
        assert!(notice.contains("docs"), "{notice}");
        assert!(
            notice.contains("not logged in for this session's agent"),
            "{notice}"
        );
        assert!(!notice.contains("http"), "{notice}");
        assert!(skipped_notice(&[]).is_none());
    }

    #[test]
    fn notices_list_a_bounded_number_of_names() {
        let names: Vec<String> = (0..40).map(|i| format!("server-{i:02}")).collect();
        let long = vec!["x".repeat(5000)];
        for notice in [
            skipped_notice(&names),
            unrouted_notice(&names),
            dropped_notice(&names, NoRoute::Mount),
        ] {
            let notice = notice.unwrap();
            assert!(notice.contains("server-07, and 32 more"), "{notice}");
            assert!(!notice.contains("server-08"), "{notice}");
            assert!(notice.len() < 1024, "{}", notice.len());
        }
        let notice = skipped_notice(&long).unwrap();
        assert!(notice.len() < 1024, "{}", notice.len());
        assert!(notice.contains(&format!("{}…", "x".repeat(MAX_LISTED_NAME))));
    }

    #[test]
    fn stdio_servers_are_untouched() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let stdio = resolved(
            McpProvenance::Global,
            ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Stdio {
                    command: "docs".into(),
                    args: vec![URL.into()],
                    env: Default::default(),
                },
            },
        );
        for expands in [true, false] {
            let out = fixture.inject(vec![stdio.clone()], expands);
            assert_eq!(out.servers.len(), 1);
            assert_eq!(out.servers[0].def, stdio.def);
            assert!(out.credentials.is_empty() && out.skipped.is_empty());
        }
    }

    #[test]
    fn sse_entries_are_left_untouched() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let entry = ProjectMcpServer {
            name: "docs".into(),
            transport: ProjectMcpTransport::Sse {
                url: URL.into(),
                headers: Default::default(),
            },
        };
        let out = fixture.inject(vec![resolved(McpProvenance::Global, entry.clone())], true);
        assert_eq!(out.servers[0].def, entry);
        assert!(out.credentials.is_empty());
    }

    #[test]
    fn project_local_login_is_scoped_to_the_main_repository() {
        let fixture = Fixture::new();
        let main = fixture.dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let worktree = fixture.dir.path().join("wt");
        repo.worktree("wt", &worktree, None).unwrap();
        let other = fixture.dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        fixture.log_in(&McpProvenance::ProjectLocal, Some(&main), URL);
        let entry = || resolved(McpProvenance::ProjectLocal, http("docs", URL, &[]));

        for config in [&main, &worktree] {
            let logins = fixture.logins(config);
            let out = inject_oauth_proxies(vec![entry()], &logins, fixture.route(), SESSION, true);
            assert!(
                proxied_id(&out.servers[0]).is_some(),
                "{}",
                config.display()
            );
        }
        let logins = fixture.logins(&other);
        let out = inject_oauth_proxies(vec![entry()], &logins, fixture.route(), SESSION, true);
        assert_eq!(proxied_id(&out.servers[0]), None, "another project");
        let global = resolved(McpProvenance::Global, http("docs", URL, &[]));
        let logins = fixture.logins(&main);
        let out = inject_oauth_proxies(vec![global], &logins, fixture.route(), SESSION, true);
        assert_eq!(proxied_id(&out.servers[0]), None, "the global entry");
    }

    #[test]
    fn agent_native_entry_with_a_stored_login_is_left_alone() {
        let fixture = Fixture::new();
        let native = McpProvenance::AgentNative {
            agent: "claude".into(),
        };
        fixture.log_in(&native, None, URL);
        let entry = resolved(native, http("docs", URL, &[]));
        for expands in [true, false] {
            let out = fixture.inject(vec![entry.clone()], expands);
            assert_eq!(out.servers.len(), 1);
            assert_eq!(out.servers[0].def, entry.def);
            assert!(out.credentials.is_empty() && out.skipped.is_empty());
            assert!(out.unrouted.is_empty());
        }
    }

    #[test]
    fn without_a_proxy_route_the_entry_is_forwarded_as_configured() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let entry = resolved(McpProvenance::Global, http("docs", URL, &[]));
        let logins = fixture.logins(fixture.dir.path());
        let out = inject_oauth_proxies(
            vec![entry.clone()],
            &logins,
            Err(Unrouted::Host),
            SESSION,
            true,
        );
        assert_eq!(out.servers[0].def, entry.def);
        assert!(out.credentials.is_empty() && out.dropped.is_empty());
        assert_eq!(out.unrouted, ["docs"]);
        let notice = unrouted_notice(&out.unrouted).unwrap();
        assert!(
            notice.contains("docs") && !notice.contains("http"),
            "{notice}"
        );
    }

    #[test]
    fn no_logins_leaves_everything() {
        let fixture = Fixture::new();
        let entry = resolved(McpProvenance::Global, http("docs", URL, &[]));
        let logins = fixture.logins(fixture.dir.path());
        assert!(logins.ids.is_empty());
        let out =
            inject_oauth_proxies(vec![entry.clone()], &logins, fixture.route(), SESSION, true);
        assert_eq!(out.servers[0].def, entry.def);
    }

    #[test]
    fn sandboxed_session_gets_the_forwarder_entry() {
        use crate::session::mcp::plugin_socket::{
            container_forwarder, container_socket, OAUTH_ROUTE_ARG, SESSION_ENV, TOKEN_ENV,
        };

        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let id = McpAuthKey::new(&McpProvenance::Global, None, "docs", URL)
            .unwrap()
            .id();
        let credential = fixture.secret.oauth_proxy_credential_for(SESSION, &id);
        let logins = fixture.logins(fixture.dir.path());
        let sandbox_url = "http://host.containers.internal:4321";
        let var = crate::plugin::mcp_serve::credential_var_name(&credential);
        let reference = format!("${{{var}}}");
        let cases = [
            (
                PluginRoute::Socket,
                ProjectMcpTransport::Stdio {
                    command: "node".into(),
                    args: vec![
                        container_forwarder(),
                        container_socket(),
                        OAUTH_ROUTE_ARG.into(),
                        id.as_str().into(),
                    ],
                    env: [
                        (TOKEN_ENV.to_string(), reference.clone()),
                        (SESSION_ENV.to_string(), SESSION.to_string()),
                    ]
                    .into(),
                },
            ),
            (
                PluginRoute::Http(sandbox_url),
                ProjectMcpTransport::Http {
                    url: format!("{sandbox_url}/mcp/oauth/{}", id.as_str()),
                    headers: [
                        ("Authorization".to_string(), format!("Bearer {reference}")),
                        ("X-AoE-Session".to_string(), SESSION.to_string()),
                    ]
                    .into(),
                },
            ),
        ];
        for (route, want) in cases {
            let route = Ok(ProxyRoute {
                route,
                secret: &fixture.secret,
            });
            let out = inject_oauth_proxies(
                vec![resolved(McpProvenance::Global, http("docs", URL, &[]))],
                &logins,
                route,
                SESSION,
                true,
            );
            let [server] = out.servers.as_slice() else {
                panic!("the entry is replaced, not added");
            };
            assert_eq!(server.def.name, "docs");
            assert_eq!(server.def.transport, want);
            let [var] = out.credentials.as_slice() else {
                panic!("one credential: {:?}", out.credentials);
            };
            assert_eq!(var.value, credential);
            assert!(var.owns("docs", &want));
            assert!(out.dropped.is_empty() && out.unrouted.is_empty());
            let text = format!("{:?}", server.def);
            for secret in [credential.as_str(), ACCESS_TOKEN, URL, "example.com"] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    #[test]
    fn sandbox_without_route_gets_a_notification_not_a_silent_drop() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        log_in(
            &fixture.dir.path().join("app"),
            McpAuthKey::new(&McpProvenance::Global, None, "wiki", URL).unwrap(),
        );
        let logins = fixture.logins(fixture.dir.path());
        let servers = vec![
            resolved(McpProvenance::Global, http("docs", URL, &[])),
            resolved(McpProvenance::Global, http("plain", URL, &[])),
            resolved(McpProvenance::Global, http("wiki", URL, &[])),
        ];
        let out = inject_oauth_proxies(
            servers,
            &logins,
            Err(Unrouted::Sandbox(NoRoute::Mount)),
            SESSION,
            true,
        );
        let names: Vec<_> = out.servers.iter().map(|s| s.def.name.as_str()).collect();
        assert_eq!(names, ["plain"], "no entry carries the upstream URL");
        assert_eq!(out.dropped, ["docs", "wiki"]);
        assert!(out.credentials.is_empty() && out.unrouted.is_empty());

        let causes = [
            NoRoute::Endpoint,
            NoRoute::Platform,
            NoRoute::Socket,
            NoRoute::Mount,
            NoRoute::Kernel,
            NoRoute::Probe,
            NoRoute::Access,
            NoRoute::Node,
            NoRoute::Host,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for cause in causes {
            let notice = dropped_notice(&out.dropped, cause).expect("one notice for the launch");
            assert!(
                notice.contains("docs, wiki") && !notice.contains("example.com"),
                "{notice}"
            );
            assert!(
                seen.insert(notice),
                "{cause:?}: one distinct notice per cause"
            );
        }
        assert!(dropped_notice(&[], NoRoute::Mount).is_none());
    }
}
