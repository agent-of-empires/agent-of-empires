//! Host-normalized ACP agent: one shape for built-in rows and plugin declarations.

use super::acp_client::{provider_env_denyreason, ProxyFailurePolicy, ProxySpec};
use super::adapters::{AgentCli, PluginAdapter};
use super::agent_compat::DeclaredCompat;
use super::agent_registry::{AgentSpec, LEGACY_AGENT};
use super::install_hints::env_allowlist_for;
use aoe_plugin_api::agent_integration::{
    AcpAdapter, AcpCompat, AcpDeclaration, AcpEnv, AcpFailurePolicy, AcpMode,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpAgentSource {
    Builtin,
    Plugin { plugin_id: String },
}

/// How far the host trusts an ACP agent: core's own row, a featured plugin's (reviewed through
/// the pinned index), or any other plugin. A reserved namespace alone is not a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Provenance {
    Builtin,
    Featured,
    Unverified,
}

impl Provenance {
    /// A compiled-in plugin ships with core, so it counts as core's own.
    pub(crate) fn of_plugin(validation: crate::plugin::registry::ValidationState) -> Self {
        use crate::plugin::registry::ValidationState;
        match validation {
            ValidationState::Builtin => Self::Builtin,
            ValidationState::Featured => Self::Featured,
            ValidationState::Community | ValidationState::Local | ValidationState::Dev => {
                Self::Unverified
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedAcpAgent {
    pub id: String,
    pub aliases: Vec<String>,
    pub display_name: String,
    /// The tool whose structured sessions spawn this agent; `None` for an agent no tool names.
    pub paired_tool: Option<String>,
    pub source: AcpAgentSource,
    /// Unverified until the registry sets it from the plugin's validation.
    pub provenance: Provenance,
    /// The adapter's launch argv (`command` plus `args`, never run through a shell), its
    /// description and env allowlist, as the spawn path reads them. For a plugin agent the
    /// proxy is not here: it is `proxy`.
    pub spec: AgentSpec,
    /// Sanitized: no key the host denies.
    pub env: AcpEnv,
    pub compat: Option<AcpCompat>,
    pub modes: Vec<AcpMode>,
    /// The declared mode a plugin session starts in when it requests none.
    pub initial_mode: Option<String>,
    pub failure_policy: ProxyFailurePolicy,
    pub adapter: Option<AcpAdapter>,
    /// The model a provider switch picks, as the adapter declares it; `None` clears the pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_switch_model: Option<String>,
    /// The plugin proxy the runner launches ahead of `spec`.
    pub proxy: Option<ProxySpec>,
    /// Why an approved takeover that declares `refuse` cannot launch; the row refuses every
    /// spawn instead of falling back to the bundled adapter.
    pub unavailable: Option<String>,
    /// The `profile` of the plugin entry that declares this agent; see
    /// `crate::acp::agent_profiles::resolve_session` for when its execution fields apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_profile: Option<aoe_plugin_api::agent_integration::AgentProfileDeclaration>,
    /// The adapter supports ACP `session/fork`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structured_fork: bool,
    /// The adapter's session id is the id `paired_tool`'s CLI resumes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transcript_shared_with_cli: bool,
}

impl ResolvedAcpAgent {
    pub(super) fn builtin(
        id: &str,
        command: &str,
        args: &[&str],
        description: &str,
    ) -> ResolvedAcpAgent {
        let allowlist: Vec<String> = env_allowlist_for(command)
            .iter()
            .map(|key| key.to_string())
            .collect();
        let (display_name, paired_tool) = match id {
            "claude-code" => (crate::acp::display_name_for(id), Some("claude")),
            _ => (crate::acp::display_name_for(id), Some(id)),
        };
        // An `acp` table needs a proxy, so the bundled declarations cannot carry this. Claude's
        // adapter applies a pinned model again on load, so a cleared pick would not reset it.
        let provider_switch_model =
            matches!(id, "claude" | "claude-code").then(|| "default".to_string());
        let structured_fork = paired_tool
            .and_then(crate::agents::native_definition)
            .is_some_and(|def| def.structured_fork);
        ResolvedAcpAgent {
            id: id.into(),
            aliases: Vec::new(),
            display_name: display_name.unwrap_or(id).into(),
            paired_tool: paired_tool.map(str::to_string),
            source: AcpAgentSource::Builtin,
            provenance: Provenance::Builtin,
            spec: AgentSpec {
                command: command.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                description: description.into(),
                env_allowlist: (!allowlist.is_empty()).then(|| allowlist.clone()),
                plugin_env: None,
                plugin_adapter: None,
            },
            env: AcpEnv {
                allowlist,
                ..AcpEnv::default()
            },
            compat: None,
            modes: Vec::new(),
            initial_mode: None,
            failure_policy: ProxyFailurePolicy::Refuse,
            adapter: None,
            provider_switch_model,
            proxy: None,
            unavailable: None,
            declared_profile: None,
            structured_fork,
            transcript_shared_with_cli: paired_tool == Some("claude"),
        }
    }

    /// The row for an approved `refuse` takeover that failed to resolve: the bundled row,
    /// owned by the plugin, that refuses to launch.
    pub(super) fn refusing(
        mut bundled: ResolvedAcpAgent,
        plugin_id: &str,
        error: &str,
    ) -> ResolvedAcpAgent {
        bundled.source = AcpAgentSource::Plugin {
            plugin_id: plugin_id.to_string(),
        };
        bundled.provenance = Provenance::Unverified;
        bundled.failure_policy = ProxyFailurePolicy::Refuse;
        bundled.unavailable = Some(format!(
            "plugin `{plugin_id}` takes over `{}` and cannot launch ({error})",
            bundled.id
        ));
        bundled
    }

    /// Resolve an approved plugin's `acp` part. `plugin_dir` is the install root the proxy
    /// must stay beneath. `bundled` is the built-in adapter the plugin takes over, which a
    /// declaration without an `adapter` keeps wrapping and a neutral boot launches.
    pub(crate) fn from_plugin(
        plugin_id: &str,
        plugin_dir: Option<&Path>,
        tool: &str,
        acp: &AcpDeclaration,
        bundled: Option<&AgentSpec>,
    ) -> Result<ResolvedAcpAgent, String> {
        let dir = plugin_dir.ok_or("plugin has no install directory")?;
        let proxy_command = resolve_beneath(dir, &acp.proxy.command)?;
        // A takeover that declares no env keeps the built-in adapter's allowlist and defaults,
        // like an absent `compat` keeps its checks.
        let env = match bundled {
            Some(spec) if acp.env == AcpEnv::default() => builtin_env(spec),
            _ => sanitize_env(&acp.env),
        };
        let adapter_compat = acp
            .compat
            .as_ref()
            .map(|compat| DeclaredCompat::from_declared(Some(compat)))
            .transpose()?;
        let (command, args) = adapter_argv(tool, acp, bundled);
        // Only a declared adapter is the plugin's own; without one the row keeps core's copy.
        let plugin_adapter = acp.adapter.as_ref().map(|adapter| PluginAdapter {
            plugin_id: plugin_id.to_string(),
            plugin_dir: dir.to_path_buf(),
            agent_id: acp.id.clone(),
            binary: command.clone(),
            args: args.clone(),
            upstream_package: adapter.upstream_package.clone(),
            upstream_pin: adapter.upstream_pin.clone(),
            package_dir: adapter.package_dir.clone(),
            agent_cli: adapter.agent_cli.as_ref().map(|cli| AgentCli {
                binary: cli.binary.clone().into(),
                env: cli.env.clone().into(),
                display_name: cli
                    .display_name
                    .clone()
                    .unwrap_or_else(|| acp.display_name.clone())
                    .into(),
            }),
            granted_digest: None,
        });
        let failure_policy = match acp.failure_policy {
            AcpFailurePolicy::NeutralBoot => ProxyFailurePolicy::NeutralBoot,
            AcpFailurePolicy::Refuse => ProxyFailurePolicy::Refuse,
        };
        Ok(ResolvedAcpAgent {
            id: acp.id.clone(),
            aliases: acp.aliases.clone(),
            display_name: acp.display_name.clone(),
            paired_tool: Some(tool.to_string()),
            source: AcpAgentSource::Plugin {
                plugin_id: plugin_id.to_string(),
            },
            provenance: Provenance::Unverified,
            spec: AgentSpec {
                command,
                args,
                description: format!("{} (plugin {plugin_id})", acp.display_name),
                env_allowlist: (!env.allowlist.is_empty()).then(|| env.allowlist.clone()),
                plugin_env: Some(env.clone()),
                plugin_adapter,
            },
            env,
            compat: acp.compat.clone(),
            modes: acp.profile.modes.clone(),
            initial_mode: acp.profile.initial_mode.clone(),
            failure_policy,
            adapter: acp.adapter.clone(),
            provider_switch_model: acp.provider_switch_model.clone(),
            proxy: Some(ProxySpec {
                plugin_id: plugin_id.to_string(),
                command: proxy_command,
                args: Vec::new(),
                failure_policy,
                display_name: acp.display_name.clone(),
                compat: adapter_compat
                    .as_ref()
                    .map(DeclaredCompat::proxy_compat)
                    .unwrap_or_default(),
                adapter: adapter_compat,
                bundled: bundled.cloned(),
            }),
            unavailable: None,
            declared_profile: None,
            structured_fork: false,
            transcript_shared_with_cli: acp.transcript_shared_with_cli.unwrap_or(false),
        })
    }

    /// Whether `other` is this plugin row, possibly as another version declares it: the same
    /// plugin's agent, running an adapter of the same binary.
    pub(crate) fn same_plugin_row(&self, other: &ResolvedAcpAgent) -> bool {
        let binary = |row: &ResolvedAcpAgent| {
            row.spec
                .plugin_adapter
                .as_ref()
                .map(|adapter| adapter.binary.clone())
        };
        self.source != AcpAgentSource::Builtin
            && (&self.id, &self.source) == (&other.id, &other.source)
            && binary(self) == binary(other)
    }

    /// The refusal of a launch this plugin row admitted and no longer stands behind.
    pub(crate) fn definition_changed(&self) -> super::acp_client::AcpError {
        let plugin_id = match &self.source {
            AcpAgentSource::Plugin { plugin_id } => plugin_id.clone(),
            AcpAgentSource::Builtin => String::new(),
        };
        super::acp_client::AcpError::AdapterDefinitionChanged { plugin_id }
    }

    /// What a spawn without a proxy may run: nothing for a row behind one, whose agent it would
    /// not be, or for a row that refuses.
    pub(super) fn in_proc_spec(&self) -> Option<&AgentSpec> {
        (self.proxy.is_none() && self.unavailable.is_none()).then_some(&self.spec)
    }

    /// Whether the adapter behind this row is the bundled one: a takeover may put a proxy in
    /// front of it, but not change its command, arguments or install.
    pub(crate) fn runs_bundled_adapter(&self) -> bool {
        self.proxy.as_ref().is_none_or(|proxy| {
            self.spec.plugin_adapter.is_none()
                && proxy.bundled.as_ref().is_some_and(|bundled| {
                    (&bundled.command, &bundled.args) == (&self.spec.command, &self.spec.args)
                })
        })
    }

    pub fn answers_to(&self, name: &str) -> bool {
        self.id == name || self.aliases.iter().any(|alias| alias == name)
    }

    /// Every name [`super::AgentRegistry::resolved`] may find this row by.
    pub fn launch_names(&self) -> impl Iterator<Item = &str> {
        let tool = self.paired_tool.as_deref();
        std::iter::once(self.id.as_str())
            .chain(self.aliases.iter().map(String::as_str))
            .chain(tool)
            .chain((tool == Some(LEGACY_AGENT.1)).then_some(LEGACY_AGENT.0))
    }
}

/// The adapter a proxy wraps: the declared upstream package's binary (its unscoped name, a
/// bare command the usual lookup resolves), else the built-in adapter being taken over, else
/// a command named like the tool. Declared `adapter_args` replace that command's arguments.
fn adapter_argv(
    tool: &str,
    acp: &AcpDeclaration,
    bundled: Option<&AgentSpec>,
) -> (String, Vec<String>) {
    let (command, args) = match (&acp.adapter, bundled) {
        (Some(adapter), _) => {
            let package = adapter.upstream_package.trim();
            (
                package.rsplit('/').next().unwrap_or(package).to_string(),
                Vec::new(),
            )
        }
        (None, Some(spec)) => (spec.command.clone(), spec.args.clone()),
        (None, None) => (tool.to_string(), Vec::new()),
    };
    if acp.adapter_args.is_empty() {
        (command, args)
    } else {
        (command, acp.adapter_args.clone())
    }
}

/// The regular file `rel` under `root`, with symlinks resolved: a link or `..` leaving the root
/// is refused, and so is a path that is not valid UTF-8.
fn resolve_beneath(root: &Path, rel: &str) -> Result<String, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("install directory is unreadable ({e})"))?;
    let path = root
        .join(rel)
        .canonicalize()
        .map_err(|e| format!("proxy command {rel:?} is unreadable ({e})"))?;
    if !path.starts_with(&root) {
        return Err(format!(
            "proxy command {rel:?} escapes the install directory"
        ));
    }
    if !path.is_file() {
        return Err(format!("proxy command {rel:?} is not a regular file"));
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| format!("proxy command {rel:?} resolves to a path that is not valid UTF-8"))
}

pub(crate) fn builtin_env(spec: &AgentSpec) -> AcpEnv {
    AcpEnv {
        allowlist: spec.env_allowlist.clone().unwrap_or_default(),
        host_only: Vec::new(),
        defaults: crate::acp::agent_compat::ExpectedAgent::from_command(&spec.command)
            .default_env()
            .iter()
            .map(|&(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    }
}

fn env_key_allowed(key: &str) -> bool {
    crate::session::environment::is_valid_env_key(key)
        && !aoe_plugin_api::agent_integration::acp_env_denied(key)
        && provider_env_denyreason(key).is_none()
}

/// Drop every key the host denies; a plugin cannot widen that set.
fn sanitize_env(env: &AcpEnv) -> AcpEnv {
    let allowlist: Vec<String> = env
        .allowlist
        .iter()
        .filter(|key| env_key_allowed(key))
        .cloned()
        .collect();
    AcpEnv {
        host_only: env
            .host_only
            .iter()
            .filter(|key| allowlist.contains(key))
            .cloned()
            .collect(),
        defaults: env
            .defaults
            .iter()
            .filter(|(key, _)| env_key_allowed(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        allowlist,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_policy_drops_host_denied_keys() {
        let env = AcpEnv {
            allowlist: [
                "EXAMPLE_KEY",
                "AOE_TOKEN",
                "AOE_ANYTHING",
                "LD_PRELOAD",
                "DYLD_X",
                "PATH",
                "NODE_OPTIONS",
                "TMPDIR",
                "bad-name",
            ]
            .map(String::from)
            .to_vec(),
            host_only: ["EXAMPLE_KEY", "LD_PRELOAD"].map(String::from).to_vec(),
            defaults: [
                ("EXAMPLE_REGION", "eu"),
                ("LD_LIBRARY_PATH", "/x"),
                ("AOE_URL", "u"),
                ("PYTHONPATH", "/x"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
        };
        let clean = sanitize_env(&env);
        assert_eq!(clean.allowlist, ["EXAMPLE_KEY"]);
        assert_eq!(clean.host_only, ["EXAMPLE_KEY"]);
        assert_eq!(
            clean.defaults.keys().collect::<Vec<_>>(),
            ["EXAMPLE_REGION"]
        );
    }

    /// A takeover without a declared adapter keeps running core's copy; one that declares
    /// an adapter named like core's runs its own.
    #[test]
    fn only_a_declared_adapter_leaves_cores_copy() {
        use crate::acp::adapters::AdapterRef;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("bin")).unwrap();
        std::fs::write(temp.path().join("bin/proxy"), "").unwrap();
        let bundled = ResolvedAcpAgent::builtin("claude-code", "claude-agent-acp", &[], "").spec;
        let declared = |adapter: &str| -> AcpDeclaration {
            toml::from_str(&format!(
                "id = \"claude-code\"\ndisplay_name = \"Claude\"\nfailure_policy = \"refuse\"\n\
                 {adapter}[proxy]\ncommand = \"bin/proxy\"\nprotocol_version = 2\n\
                 primitive_schema_version = 3\n"
            ))
            .unwrap()
        };
        let owner = |acp: &AcpDeclaration| {
            ResolvedAcpAgent::from_plugin("acme", Some(temp.path()), "claude", acp, Some(&bundled))
                .unwrap()
                .spec
                .adapter_ref()
        };
        assert_eq!(
            owner(&declared("")),
            Some(AdapterRef::Core("claude-agent-acp"))
        );
        let own = declared(
            "[adapter]\nupstream_package = \"@agentclientprotocol/claude-agent-acp\"\n\
             upstream_pin = \"1.0.0\"\npackage_dir = \"adapter\"\n",
        );
        assert!(matches!(
            owner(&own),
            Some(AdapterRef::Plugin(p)) if p.binary == "claude-agent-acp" && p.plugin_id == "acme"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn proxy_command_must_resolve_beneath_the_install_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/proxy"), "").unwrap();
        std::fs::create_dir_all(root.join("bin/dir")).unwrap();
        std::fs::write(temp.path().join("outside"), "").unwrap();
        std::os::unix::fs::symlink(temp.path().join("outside"), root.join("bin/link")).unwrap();

        assert!(resolve_beneath(&root, "bin/proxy").is_ok());
        for rel in [
            "bin/link",
            "../outside",
            "/etc/hosts",
            "bin/missing",
            "bin/dir",
            "bin",
        ] {
            assert!(resolve_beneath(&root, rel).is_err(), "{rel}");
        }
    }
}
