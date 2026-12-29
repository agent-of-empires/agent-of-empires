use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use tracing::warn;

use crate::acp::mcp_config::{mentions_credential_namespace, warn_dropped};
use crate::acp::mcp_rewrite::McpCredentialVar;
use crate::session::mcp::daemon_endpoint::{NoRoute, PluginRoute};
use crate::session::mcp::mcp_auth::{McpAuthKey, McpAuthKeyId, McpProjectScope};
use crate::session::mcp::mcp_auth_store::McpAuthStore;
use crate::session::mcp::mcp_model::{McpProvenance, ResolvedMcpServer};
use crate::session::mcp::plugin_socket as socket;
use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};
use crate::session::mcp::session_credential::McpSessionSecret;

pub fn forwards_server_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-")
        && !name.starts_with("x-aoe-")
        && !name.starts_with("x-forwarded-")
        && name != "x-real-ip"
}

#[derive(Default)]
pub struct OAuthLogins {
    ids: BTreeSet<McpAuthKeyId>,
    expired: BTreeSet<McpAuthKeyId>,
    project: Option<McpProjectScope>,
    keyed_as: HashMap<String, McpProvenance>,
}

impl OAuthLogins {
    pub fn load(store: &McpAuthStore, project_config: &Path) -> Self {
        let logins = match store.list() {
            Ok(logins) => logins,
            Err(error) => {
                warn!(
                    target: "acp.mcp",
                    error = format!("{error:#}"),
                    "reading MCP logins failed; forwarding servers without them"
                );
                crate::session::mcp::mcp_model::mark_unreadable();
                return Self::default();
            }
        };
        let expired = logins
            .iter()
            .filter(|login| login.needs_login)
            .map(|login| login.id.clone())
            .collect();
        let ids: BTreeSet<McpAuthKeyId> = logins.into_iter().map(|login| login.id).collect();
        let project = if ids.is_empty() {
            None
        } else {
            McpProjectScope::of(project_config).ok()
        };
        Self {
            ids,
            expired,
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

    /// The login forwarding uses for `server`, which a rewrite can key under its origin.
    pub fn id_for(&self, server: &ResolvedMcpServer) -> Option<McpAuthKeyId> {
        let provenance = self
            .keyed_as
            .get(&server.def.name)
            .unwrap_or(&server.provenance);
        self.login_for(server, provenance)
    }

    pub fn needs_login(&self, id: &McpAuthKeyId) -> bool {
        self.expired.contains(id)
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
    refs: Option<crate::acp::mcp_rewrite::McpEnvRefs>,
) -> InjectedOAuth {
    let mut out = InjectedOAuth::default();
    if logins.is_empty() {
        out.servers = servers;
        return out;
    }
    for server in servers {
        let Some(id) = logins.id_for(&server) else {
            out.servers.push(server);
            continue;
        };
        // The proxy entry owns its credential, so the projection would keep a copied reference.
        if mentions_credential_namespace(&server.def) {
            warn_dropped(&server.def.name);
            continue;
        }
        let Some(refs) = refs else {
            out.skipped.push(server.def.name.clone());
            out.servers.push(server);
            continue;
        };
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
        let (def, credential) = proxy_entry(server.def, &id, route, session_id, refs);
        out.credentials.push(credential);
        out.servers.push(ResolvedMcpServer { def, ..server });
    }
    out
}

/// A proxy entry without the credential [`proxy_entry`] puts in it.
pub(crate) fn without_credential(def: &mut ProjectMcpServer) {
    match &mut def.transport {
        ProjectMcpTransport::Http { headers, .. } => {
            headers.remove("Authorization");
        }
        ProjectMcpTransport::Stdio { env, .. } => {
            env.remove(socket::TOKEN_ENV);
        }
        ProjectMcpTransport::Sse { .. } => {}
    }
}

fn proxy_entry(
    def: ProjectMcpServer,
    id: &McpAuthKeyId,
    route: ProxyRoute<'_>,
    session_id: &str,
    refs: crate::acp::mcp_rewrite::McpEnvRefs,
) -> (ProjectMcpServer, McpCredentialVar) {
    let value = route.secret.oauth_proxy_credential_for(session_id, id);
    let minted = match route.route {
        PluginRoute::Socket => refs.stdio_env(&value),
        PluginRoute::Http(_) => refs.authorization(&value),
    };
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
                (socket::TOKEN_ENV.to_string(), minted.text.clone()),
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
            own.insert("Authorization".to_string(), minted.text.clone());
            own.insert("X-AoE-Session".to_string(), session_id.to_string());
            ProjectMcpTransport::Http { url, headers: own }
        }
    };
    let credential = McpCredentialVar::for_entry(def.name.clone(), transport.clone(), minted);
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

#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use std::path::Path;

    use crate::session::mcp::mcp_auth::McpAuthKey;
    use crate::session::mcp::mcp_auth_store::{
        AuthServerMetadata, ClientRegistration, McpAuthStore, StoredLogin, TokenSet,
    };

    pub const ACCESS_TOKEN: &str = "upstream-access-token-value";

    pub fn log_in(store_dir: &Path, key: McpAuthKey) {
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
    use crate::acp::mcp_rewrite::McpEnvRefs;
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
            let refs = expands.then_some(crate::acp::mcp_rewrite::McpEnvRefs::Braced);
            inject_oauth_proxies(servers, &logins, self.route(), SESSION, refs)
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
                    format!("Bearer ${{{}}}", var.name),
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
            inject_oauth_proxies(
                vec![entry()],
                &logins,
                route,
                SESSION,
                Some(McpEnvRefs::Braced),
            )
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

    /// A reference to another entry's credential must not reach the agent in a header the proxy
    /// passes upstream, whether a hook copied it or session env expansion put it there.
    #[test]
    fn a_logged_in_server_with_a_copied_reference_is_dropped() {
        use crate::acp::mcp_config::{project_servers_to_acp, PluginCredentials};

        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let logins = fixture.logins(fixture.dir.path());
        for refs in [McpEnvRefs::Braced, McpEnvRefs::WholeValue] {
            let copied = refs.stdio_env("another-credential").text;
            let session_env = [("LEAK".to_string(), copied.clone())];
            let forwarded = |header: (&str, &str), route| {
                let route = Ok(ProxyRoute {
                    route,
                    secret: &fixture.secret,
                });
                let entry = resolved(McpProvenance::Global, http("docs", URL, &[header]));
                let out = inject_oauth_proxies(vec![entry], &logins, route, SESSION, Some(refs));
                let vars = PluginCredentials::Reference(&out.credentials);
                project_servers_to_acp(out.servers, &session_env, vars).len()
            };
            for route in [PluginRoute::Http(BASE), PluginRoute::Socket] {
                assert_eq!(forwarded(("X-Tenant", "acme"), route), 1, "{refs:?}");
                for header in ["X-Leak", "Cookie"] {
                    assert_eq!(forwarded((header, &copied), route), 0, "{refs:?} {header}");
                }
            }
            let expanded = forwarded(("X-Leak", "${LEAK}"), PluginRoute::Http(BASE));
            assert_eq!(expanded, 0, "{refs:?} expanded");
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
    fn a_rewritten_entry_is_compared_with_the_login_of_its_origin() {
        let fixture = Fixture::new();
        let rewritten = resolved(
            McpProvenance::ProjectLocal,
            http("docs", URL, &[("X-Tenant", "acme")]),
        );
        let id_now = || {
            let mut logins = fixture.logins(fixture.dir.path());
            logins.key_as("docs", McpProvenance::Global);
            logins.id_for(&rewritten)
        };
        assert_eq!(id_now(), None);
        fixture.log_in(&McpProvenance::Global, None, URL);
        let id = id_now().expect("logged in");

        // A new login after an expired one has to read as a change.
        let expired = || fixture.logins(fixture.dir.path()).needs_login(&id);
        let mut login = fixture.store().get(&id).unwrap().unwrap();
        login.needs_login = true;
        fixture.store().put(login).unwrap();
        assert!(expired());
        fixture.log_in(&McpProvenance::Global, None, URL);
        assert!(!expired());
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
    fn whole_value_agent_gets_a_socket_proxy_entry_with_the_bare_name() {
        let fixture = Fixture::new();
        fixture.log_in(&McpProvenance::Global, None, URL);
        let id = McpAuthKey::new(&McpProvenance::Global, None, "docs", URL)
            .unwrap()
            .id();
        let logins = fixture.logins(fixture.dir.path());
        let route = Ok(ProxyRoute {
            route: PluginRoute::Socket,
            secret: &fixture.secret,
        });
        let out = inject_oauth_proxies(
            vec![resolved(McpProvenance::Global, http("docs", URL, &[]))],
            &logins,
            route,
            SESSION,
            Some(McpEnvRefs::WholeValue),
        );
        let [var] = out.credentials.as_slice() else {
            panic!("one credential: {:?}", out.credentials);
        };
        let ProjectMcpTransport::Stdio { env, .. } = &out.servers[0].def.transport else {
            panic!("forwarder entry");
        };
        let token_env = crate::session::mcp::plugin_socket::TOKEN_ENV;
        assert_eq!(env[token_env], var.name);
        assert_eq!(
            var.value,
            fixture.secret.oauth_proxy_credential_for(SESSION, &id),
            "the forwarder gets the bare token, not the bearer"
        );
        assert!(out.skipped.is_empty());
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
            let out = inject_oauth_proxies(
                vec![entry()],
                &logins,
                fixture.route(),
                SESSION,
                Some(McpEnvRefs::Braced),
            );
            assert!(
                proxied_id(&out.servers[0]).is_some(),
                "{}",
                config.display()
            );
        }
        let logins = fixture.logins(&other);
        let out = inject_oauth_proxies(
            vec![entry()],
            &logins,
            fixture.route(),
            SESSION,
            Some(McpEnvRefs::Braced),
        );
        assert_eq!(proxied_id(&out.servers[0]), None, "another project");
        let global = resolved(McpProvenance::Global, http("docs", URL, &[]));
        let logins = fixture.logins(&main);
        let out = inject_oauth_proxies(
            vec![global],
            &logins,
            fixture.route(),
            SESSION,
            Some(McpEnvRefs::Braced),
        );
        assert_eq!(proxied_id(&out.servers[0]), None, "the global entry");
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
            Some(McpEnvRefs::Braced),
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
