//! Named agent registry: maps an agent name (e.g. `claude`, `pi`) to a spawn command.

use super::acp_client::ProxySpec;
use super::agent_profiles::{resolve, SessionProfile};
use super::resolved_agent::{AcpAgentSource, Provenance, ResolvedAcpAgent};

/// The bundled adapter retired in v086. Existing sessions and commands that
/// name it get an explicit refusal instead of a silent fallback.
pub const RETIRED_BUNDLED_AGENT: &str = "aoe-agent";

/// A legacy agent name and the tool it stands for.
pub(super) const LEGACY_AGENT: (&str, &str) = ("claude-code", "claude");

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub command: String,
    pub args: Vec<String>,
    /// Shown in the settings TUI and `aoe acp agents`.
    pub description: String,
    /// Provider env vars forwarded on top of `ALWAYS_FORWARD_ENV` in `acp_client/spawn.rs`.
    pub env_allowlist: Option<Vec<String>>,
    /// The env a plugin declared for its adapter: its `defaults` replace the built-in adapter
    /// defaults and its `host_only` keys stay out of a sandbox. `None` for a built-in or custom agent.
    #[serde(default)]
    pub plugin_env: Option<aoe_plugin_api::agent_integration::AcpEnv>,
    /// The adapter a plugin declared, installed from its own lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_adapter: Option<crate::acp::adapters::PluginAdapter>,
}

impl AgentSpec {
    /// Who installs the adapter `command` runs: the declaring plugin, else core for a
    /// command core pins. `None` for a command looked up on PATH.
    pub fn adapter_ref(&self) -> Option<crate::acp::adapters::AdapterRef> {
        use crate::acp::adapters::{lookup, AdapterRef};
        match &self.plugin_adapter {
            Some(adapter) if adapter.binary == self.command => {
                Some(AdapterRef::Plugin(Box::new(adapter.clone())))
            }
            _ => lookup(&self.command).map(|adapter| AdapterRef::Core(adapter.binary)),
        }
    }

    /// Allowlisted keys a plugin declared meaningless in a container.
    pub(crate) fn host_only_env(&self) -> &[String] {
        self.plugin_env
            .as_ref()
            .map_or(&[], |env| env.host_only.as_slice())
    }

    /// Build a spec from a custom agent's `agent_acp_cmd` string.
    pub fn from_acp_cmd(name: &str, cmd: &str) -> Result<AgentSpec, String> {
        let argv = shell_words::split(cmd).map_err(|e| {
            format!("custom agent `{name}` has a malformed structured view command ({e})")
        })?;
        let mut argv = argv.into_iter();
        let command = argv
            .next()
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| format!("custom agent `{name}` has an empty structured view command"))?;
        Ok(AgentSpec {
            command,
            args: argv.collect(),
            description: format!("Custom Agent `{name}`"),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        })
    }
}

/// True the first time a `(plugin, agent, reason)` is seen, so a registry rebuilt per
/// resolution does not repeat the warning.
fn first_warning(plugin: &str, agent: &str, reason: &str) -> bool {
    static WARNED: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashSet<(String, String, String)>>,
    > = std::sync::LazyLock::new(Default::default);
    WARNED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert((plugin.to_owned(), agent.to_owned(), reason.to_owned()))
}

/// The tool `name` stands for, itself unless it is a legacy name.
pub(super) fn current_tool_name(name: &str) -> &str {
    if name == LEGACY_AGENT.0 {
        LEGACY_AGENT.1
    } else {
        name
    }
}

/// The outcome of [`AgentRegistry::resolve_spec`].
#[derive(Debug)]
pub struct SpawnSpec {
    pub spec: AgentSpec,
    /// False for the user's own `agent_acp_cmd`.
    pub from_registry: bool,
    pub proxy: Option<ProxySpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentRegistry {
    pub agents: HashMap<String, ResolvedAcpAgent>,
}

impl AgentRegistry {
    /// One entry per tool with a published ACP server, plus the built-in agent, plus the
    /// approved plugins' ACP agents from one snapshot of the plugin registry.
    pub fn with_defaults() -> Self {
        Self::with_snapshot(&crate::plugin::registry())
    }

    pub fn with_snapshot(plugins: &crate::plugin::PluginRegistry) -> Self {
        let mut registry = Self::builtin();
        registry.merge_plugin_agents(plugins);
        registry
    }

    /// The env a takeover of `tool` keeps when it declares none.
    pub(crate) fn builtin_env_for(tool: &str) -> Option<aoe_plugin_api::agent_integration::AcpEnv> {
        let registry = Self::builtin();
        let agent = registry.paired_agent(tool)?;
        Some(crate::acp::resolved_agent::builtin_env(&agent.spec))
    }

    fn builtin() -> Self {
        // (name, command, args, description)
        let defaults: Vec<(&str, &str, &[&str], &str)> = vec![
            (
                "claude",
                "claude-agent-acp",
                &[],
                "Anthropic Claude Code; aoe installs its connector",
            ),
            // Legacy alias from older session records.
            (
                "claude-code",
                "claude-agent-acp",
                &[],
                "Alias for `claude` (legacy name)",
            ),
            (
                "opencode",
                "opencode",
                &["acp"],
                "OpenCode (SST), started with `opencode acp`",
            ),
            (
                "gemini",
                "gemini",
                &["--acp"],
                "Google Gemini CLI, started with `gemini --acp`",
            ),
            (
                "codex",
                "codex-acp",
                &[],
                "OpenAI Codex CLI; aoe installs its connector",
            ),
            (
                "vibe",
                "vibe-acp",
                &[],
                "Mistral Vibe, started with `vibe-acp`",
            ),
            (
                "pi",
                "pi-acp",
                &[],
                "Pi coding agent (`pi`); aoe installs its connector",
            ),
            (
                "omp",
                "omp",
                &["acp"],
                "Oh My Pi coding agent, started with `omp acp`",
            ),
            (
                "kimi",
                "kimi",
                &["acp"],
                "Kimi Code (Moonshot AI), started with `kimi acp`",
            ),
            (
                "prime-agent",
                "prime-agent",
                &["--mode", "acp"],
                "PrimeIntellect Prime Agent, started with `prime-agent --mode acp`",
            ),
        ];
        #[cfg(debug_assertions)]
        let defaults = {
            let mut defaults = defaults;
            if crate::agents::fake_agent_enabled() {
                defaults.push((
                    "fake-agent",
                    "fake-agent-acp",
                    &[],
                    "Test-only agent, served by the fake ACP adapter",
                ));
            }
            defaults
        };
        let agents = defaults
            .into_iter()
            .map(|(name, command, args, description)| {
                (
                    name.to_string(),
                    ResolvedAcpAgent::builtin(name, command, args, description),
                )
            })
            .collect();
        Self { agents }
    }

    /// Add each active plugin's `acp` declaration that passes the same gate as plugin launch
    /// declarations. Plugin-vs-plugin name collisions drop both sides. A takeover of a bundled
    /// tool replaces the built-in rows paired to it; any other built-in id or alias wins. An
    /// edited plugin only refuses what it took over, so it is no rival to an active one.
    fn merge_plugin_agents(&mut self, plugins: &crate::plugin::PluginRegistry) {
        use crate::plugin::agent_integration::acp_declaration_applies;
        let candidates: Vec<_> = plugins
            .active()
            .chain(plugins.edited())
            .flat_map(|plugin| {
                plugin
                    .manifest
                    .agent_integrations
                    .iter()
                    .filter(move |entry| {
                        entry.acp.is_some() && acp_declaration_applies(plugin, entry)
                    })
                    .map(move |entry| (plugin, entry))
            })
            .filter_map(|(plugin, entry)| {
                Some((
                    plugin,
                    entry.tool.as_str(),
                    entry.acp.as_ref()?,
                    entry.profile.as_ref(),
                ))
            })
            .collect();
        // Every name the built-in rows answer to, taken before a takeover removes any row.
        // The retired bundled name stays reserved so no plugin can claim a legacy session.
        let reserved: std::collections::HashSet<String> = self
            .agents
            .values()
            .flat_map(|builtin| {
                std::iter::once(&builtin.id)
                    .chain(&builtin.aliases)
                    .chain(&builtin.paired_tool)
                    .cloned()
            })
            .chain(std::iter::once(RETIRED_BUNDLED_AGENT.to_string()))
            .collect();
        // A reserved name is claimable only by a takeover of the tool that owns it; any other
        // claim cannot make that takeover ambiguous and collides with the built-in below.
        let owners: std::collections::HashSet<(String, String)> = self
            .agents
            .values()
            .filter_map(|builtin| {
                let tool = builtin.paired_tool.as_ref()?;
                Some(
                    std::iter::once(&builtin.id)
                        .chain(&builtin.aliases)
                        .chain(&builtin.paired_tool)
                        .map(|name| (tool.clone(), name.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .flatten()
            .collect();
        let rivals = |of: &crate::plugin::LoadedPlugin| {
            let edited = !of.active();
            candidates
                .iter()
                .enumerate()
                .filter(move |(_, (other, ..))| edited || other.active())
        };
        let claims = |name: &str, plugin: &crate::plugin::LoadedPlugin| {
            rivals(plugin)
                .filter(|(_, (_, tool, acp, _))| {
                    (acp.id == name || acp.aliases.iter().any(|a| a == name))
                        && (!reserved.contains(name)
                            || owners.contains(&(tool.to_string(), name.to_string())))
                })
                .count()
        };
        let collision = |id: &String, aliases: &[String], replaced: &[String]| {
            std::iter::once(id)
                .chain(aliases)
                .find(|name| reserved.contains(*name) && !replaced.contains(name))
                .cloned()
        };
        for (index, (plugin, tool, acp, profile)) in candidates.iter().enumerate() {
            let ambiguous = std::iter::once(&acp.id)
                .chain(&acp.aliases)
                .any(|name| claims(name, plugin) > 1)
                || rivals(plugin)
                    .filter(|(_, (_, other, _, _))| other == tool)
                    .count()
                    > 1
                || rivals(plugin).filter(|(other, _)| *other != index).any(
                    |(_, (_, other_tool, other, _))| {
                        (!reserved.contains(*tool)
                            && (other.id == *tool || other.aliases.iter().any(|a| a == tool)))
                            || (!reserved.contains(*other_tool)
                                && std::iter::once(&acp.id)
                                    .chain(&acp.aliases)
                                    .any(|name| name == other_tool))
                    },
                );
            if ambiguous {
                if first_warning(plugin.id(), &acp.id, "ambiguous") {
                    tracing::warn!(target: "plugin.agents", plugin = plugin.id(), %tool, agent = %acp.id,
                        "ACP agent id, alias or tool is claimed by more than one declaration; ignoring it");
                }
                continue;
            }
            let replaced: Vec<String> = if crate::plugin::bundled_agents::contains(tool) {
                self.paired_ids(tool)
            } else {
                Vec::new()
            };
            if !plugin.active() {
                if collision(&acp.id, &acp.aliases, &replaced).is_none() {
                    let error = format!(
                        "a file it runs changed since it was approved; `aoe plugin update {}` reinstalls it",
                        plugin.id()
                    );
                    self.refuse_takeover(plugin, tool, acp, &error);
                }
                continue;
            }
            let bundled = replaced
                .iter()
                .filter_map(|id| self.agents.get(id))
                .min_by_key(|builtin| (builtin.id != *tool, builtin.id.as_str()))
                .map(|builtin| builtin.spec.clone());
            let mut agent = match ResolvedAcpAgent::from_plugin(
                plugin.id(),
                plugin.dir.as_deref(),
                tool,
                acp,
                bundled.as_ref(),
            ) {
                Ok(agent) => agent,
                Err(error) => {
                    if let Some(name) = collision(&acp.id, &acp.aliases, &replaced) {
                        if first_warning(plugin.id(), &acp.id, &format!("collides:{name}")) {
                            tracing::warn!(target: "plugin.agents", plugin = plugin.id(), agent = %acp.id, existing = %name,
                                "plugin ACP agent collides with a built-in name; preserving it");
                        }
                        continue;
                    }
                    if first_warning(plugin.id(), &acp.id, &error) {
                        tracing::warn!(target: "plugin.agents", plugin = plugin.id(), %tool, agent = %acp.id, %error,
                            "plugin ACP agent cannot be resolved; ignoring it");
                    }
                    self.refuse_takeover(plugin, tool, acp, &error);
                    continue;
                }
            };
            if let Some(name) = collision(&agent.id, &agent.aliases, &replaced) {
                if first_warning(plugin.id(), &agent.id, &format!("collides:{name}")) {
                    tracing::warn!(target: "plugin.agents", plugin = plugin.id(), agent = %agent.id, existing = %name,
                        "plugin ACP agent collides with a built-in name; preserving it");
                }
                continue;
            }
            if let Some(adapter) = agent.spec.plugin_adapter.as_mut() {
                adapter.granted_digest = plugins
                    .granted_adapter_digest(plugin.id(), &acp.id)
                    .map(str::to_string);
            }
            agent.provenance = Provenance::of_plugin(plugin.validation);
            agent.declared_profile = profile.cloned();
            // A takeover that says nothing keeps the bundled agent's answer.
            agent.structured_fork = acp.structured_fork.unwrap_or_else(|| {
                replaced
                    .iter()
                    .filter_map(|id| self.agents.get(id))
                    .any(|bundled| bundled.structured_fork)
            });
            // A takeover that says nothing keeps the replaced adapter's answer.
            if acp.transcript_shared_with_cli.is_none() {
                agent.transcript_shared_with_cli = replaced.iter().any(|id| {
                    self.agents
                        .get(id)
                        .is_some_and(|row| row.transcript_shared_with_cli)
                });
            }
            if profile.is_some_and(|declared| {
                SessionProfile::trusted(agent.provenance)
                    && resolve(&agent.id).execution.merged(declared).is_none()
            }) && first_warning(plugin.id(), &agent.id, "overlapping-aliases")
            {
                tracing::warn!(target: "plugin.agents", plugin = plugin.id(), agent = %agent.id,
                    "plugin ACP agent's declared aliases overlap the clear and compact commands; ignoring its execution settings");
            }
            for id in replaced {
                self.agents.remove(&id);
            }
            self.agents.insert(agent.id.clone(), agent);
        }
    }

    fn paired_ids(&self, tool: &str) -> Vec<String> {
        self.agents
            .values()
            .filter(|agent| agent.paired_tool.as_deref() == Some(tool))
            .map(|agent| agent.id.clone())
            .collect()
    }

    /// An approved takeover that refuses on failure must not fall back to the bundled adapter
    /// it replaces, which would run without its proxy.
    fn refuse_takeover(
        &mut self,
        plugin: &crate::plugin::LoadedPlugin,
        tool: &str,
        acp: &aoe_plugin_api::agent_integration::AcpDeclaration,
        error: &str,
    ) {
        use aoe_plugin_api::agent_integration::AcpFailurePolicy;
        if acp.failure_policy != AcpFailurePolicy::Refuse
            || !crate::plugin::bundled_agents::contains(tool)
        {
            return;
        }
        let Some(bundled) = self.builtin_row(tool).cloned() else {
            return;
        };
        let mut row = ResolvedAcpAgent::refusing(bundled, plugin.id(), error);
        // A custom agent can inherit the takeover by alias.
        row.aliases = acp.aliases.clone();
        row.provenance = Provenance::of_plugin(plugin.validation);
        self.agents.retain(|_, agent| {
            agent.source != AcpAgentSource::Builtin || agent.paired_tool.as_deref() != Some(tool)
        });
        self.agents.insert(row.id.clone(), row);
    }

    /// The agent `name` addresses: by id, by alias, else the agent paired to the tool `name`
    /// (`LEGACY_AGENT` included), so a takeover that removed the built-in rows still
    /// answers to their persisted names.
    pub fn resolved(&self, name: &str) -> Option<&ResolvedAcpAgent> {
        self.agents
            .get(name)
            .or_else(|| self.agents.values().find(|agent| agent.answers_to(name)))
            .or_else(|| self.paired_agent(current_tool_name(name)))
    }

    /// A built-in row named `name`, which no plugin or user config can shadow.
    pub fn builtin_row(&self, name: &str) -> Option<&ResolvedAcpAgent> {
        self.agents
            .get(name)
            .filter(|agent| agent.source == AcpAgentSource::Builtin)
    }

    /// The built-in or plugin base `tool` inherits via `agent_detect_as`.
    pub fn inherited_base(
        &self,
        tool: &str,
        agent_detect_as: &HashMap<String, String>,
    ) -> Option<String> {
        let base = agent_detect_as.get(tool)?;
        self.get(base).map(|_| base.clone())
    }

    /// What the plugin row a launch was prepared from, `admitted`, declares now; `None` when
    /// that row is gone.
    pub fn current_row(&self, admitted: &ResolvedAcpAgent) -> Option<&ResolvedAcpAgent> {
        self.agents
            .get(&admitted.id)
            .filter(|row| row.same_plugin_row(admitted))
    }

    /// The registry row whose adapter a spawn of `name` runs, by the precedence of
    /// [`Self::resolve_spec`]; `None` when the user's own command or no row serves it.
    pub fn launched_row(
        &self,
        name: &str,
        session: &crate::session::config::SessionConfig,
    ) -> Option<&ResolvedAcpAgent> {
        if let Some(agent) = self.builtin_row(name) {
            return Some(agent);
        }
        if self.runs_own_command(name, session) {
            return None;
        }
        if let Some(base) = self.inherited_base(name, &session.agent_detect_as) {
            return self.resolved(&base);
        }
        self.resolved(name)
    }

    /// Whether a spawn of `name` runs the user's `agent_acp_cmd`.
    fn runs_own_command(
        &self,
        name: &str,
        session: &crate::session::config::SessionConfig,
    ) -> bool {
        self.builtin_row(name).is_none() && session.agent_acp_cmd.contains_key(name)
    }

    /// What a spawn of `name` runs. A built-in row wins, then the user's `agent_acp_cmd` and
    /// `agent_detect_as` base, then a plugin row, so a plugin never shadows a name the user
    /// configured. A plugin row brings its proxy, also when inherited as a base.
    pub fn resolve_spec(
        &self,
        name: &str,
        session: &crate::session::config::SessionConfig,
    ) -> Result<Option<SpawnSpec>, String> {
        let from_registry = |spec: &AgentSpec, proxy: Option<&ProxySpec>| SpawnSpec {
            spec: spec.clone(),
            from_registry: true,
            proxy: proxy.cloned(),
        };
        if let Some(agent) = self.builtin_row(name) {
            return Ok(Some(from_registry(&agent.spec, None)));
        }
        if let Some(cmd) = session.agent_acp_cmd.get(name) {
            return AgentSpec::from_acp_cmd(name, cmd).map(|spec| {
                Some(SpawnSpec {
                    spec,
                    from_registry: false,
                    proxy: None,
                })
            });
        }
        match self.launched_row(name, session) {
            Some(agent) if agent.unavailable.is_some() => {
                Err(agent.unavailable.clone().unwrap_or_default())
            }
            row => Ok(row.map(|agent| from_registry(&agent.spec, agent.proxy.as_ref()))),
        }
    }

    pub fn get(&self, name: &str) -> Option<&AgentSpec> {
        self.resolved(name).map(|agent| &agent.spec)
    }

    /// The agent paired to `tool`: the one whose id is the tool's own name when several are.
    pub fn paired_agent(&self, tool: &str) -> Option<&ResolvedAcpAgent> {
        self.agents
            .values()
            .filter(|agent| agent.paired_tool.as_deref() == Some(tool))
            .min_by_key(|agent| (agent.id != tool, agent.id.as_str()))
    }

    /// The agent a structured session of `tool` runs: its paired agent, else one named `tool`.
    pub fn for_tool(&self, tool: &str) -> Option<&ResolvedAcpAgent> {
        self.paired_agent(tool).or_else(|| self.resolved(tool))
    }

    /// The name to show users for `name`: the declared name of the registry row a spawn of it
    /// runs, else the name of the tool `name`. A wrapper or custom agent takes no plugin name,
    /// and the user's own command takes no tool name where it replaces an ACP row.
    pub fn display_name<'a>(
        &'a self,
        name: &'a str,
        session: &crate::session::config::SessionConfig,
    ) -> Cow<'a, str> {
        let row = self.launched_row(name, session);
        self.name_of_row(name, session, row, self.runs_own_command(name, session))
    }

    /// Whether `name` is a wrapper that spawns as `base`: its `agent_detect_as`, with no
    /// command of its own.
    pub fn wraps(
        &self,
        name: &str,
        base: &str,
        session: &crate::session::config::SessionConfig,
    ) -> bool {
        self.builtin_row(name).is_none()
            && !session.agent_acp_cmd.contains_key(name)
            && self
                .inherited_base(name, &session.agent_detect_as)
                .is_some_and(|found| found == base)
    }

    fn name_of_row<'a>(
        &'a self,
        name: &'a str,
        session: &crate::session::config::SessionConfig,
        row: Option<&'a ResolvedAcpAgent>,
        own_command: bool,
    ) -> Cow<'a, str> {
        let replaced = own_command && self.for_tool(name).is_some();
        let wrapper = self.builtin_row(name).is_none()
            && self
                .inherited_base(name, &session.agent_detect_as)
                .is_some();
        row.filter(|_| !wrapper)
            .map(|row| row.display_name.as_str())
            .or_else(|| display_name_for(name))
            .map(Cow::Borrowed)
            .or_else(|| {
                tool_label(session, name)
                    .filter(|_| !wrapper && !replaced)
                    .map(Cow::Owned)
            })
            .unwrap_or(Cow::Borrowed(name))
    }

    /// [`Self::display_name`] of each of `names`, with the id added where two share one, as
    /// `claude` and its legacy alias `claude-code` do.
    pub fn distinct_display_names(
        &self,
        names: &[&str],
        session: &crate::session::config::SessionConfig,
    ) -> Vec<String> {
        let shown: Vec<Cow<str>> = names
            .iter()
            .map(|name| self.display_name(name, session))
            .collect();
        let mut labels: Vec<String> = shown.iter().map(|label| label.to_string()).collect();
        // A declared name can spell a suffixed label, so repeat until none is shared. A label
        // equal to its base takes its id, so each takes it once.
        loop {
            let shared: Vec<usize> = (0..labels.len())
                .filter(|&i| labels[i] == shown[i])
                .filter(|&i| labels.iter().filter(|other| **other == labels[i]).count() > 1)
                .collect();
            if shared.is_empty() {
                return labels;
            }
            for i in shared {
                labels[i] = format!("{} ({})", shown[i], names[i]);
            }
        }
    }

    /// Entries sorted by name.
    pub fn list(&self) -> Vec<(&String, &AgentSpec)> {
        let mut entries: Vec<_> = self.agents.iter().map(|(n, a)| (n, &a.spec)).collect();
        entries.sort_by_key(|(n, _)| n.as_str());
        entries
    }
}

/// The built-in base `tool` inherits via `agent_detect_as`, when that base has an ACP adapter.
pub fn inherited_acp_base(tool: &str, agent_detect_as: &HashMap<String, String>) -> Option<String> {
    AgentRegistry::with_defaults().inherited_base(tool, agent_detect_as)
}

/// Whether `agent` always runs in Yolo mode in `view`, judged by what that view launches. A
/// terminal session runs a known agent's own CLI, else its `agent_detect_as` base's; a
/// structured one runs the agent's built-in or own valid adapter, else the base's.
pub fn runs_always_yolo(
    agent: &str,
    view: crate::session::View,
    agent_acp_cmd: &HashMap<String, String>,
    agent_detect_as: &HashMap<String, String>,
) -> bool {
    let base = agent_detect_as.get(agent).filter(|base| match view {
        crate::session::View::Terminal => crate::agents::get_agent(agent).is_none(),
        crate::session::View::Structured => {
            let registry = AgentRegistry::with_defaults();
            registry.builtin_row(agent).is_none()
                && registry.get(base).is_some()
                && !agent_acp_cmd
                    .get(agent)
                    .is_some_and(|cmd| AgentSpec::from_acp_cmd(agent, cmd).is_ok())
        }
    });
    crate::agents::is_always_yolo(base.map_or(agent, String::as_str))
}

/// The name users know a registry agent by, for headlines such as
/// "Codex couldn't start".
pub fn display_name_for(agent: &str) -> Option<&'static str> {
    crate::agents::native_definition(current_tool_name(agent)).map(|def| def.display_name)
}

/// The name `/api/agents` gives `tool`: a built-in keeps its name, and a user's custom agent
/// shadows a plugin tool.
pub fn tool_label(session: &crate::session::config::SessionConfig, tool: &str) -> Option<String> {
    let shadowed = crate::agents::get_agent(tool).is_none()
        && session
            .custom_agents
            .get(tool)
            .is_some_and(|command| !command.trim().is_empty());
    crate::agents::labels_for(tool)
        .filter(|_| !shadowed)
        .map(|(name, _)| name)
}

/// The agent a structured-view session of `tool` spawns as: an explicit override, the tool's
/// built-in row, the user's custom command or inherited base, the plugin agent for the tool,
/// then the configured default agent.
pub fn pick_acp_agent_name(
    registry: &AgentRegistry,
    session: &crate::session::config::SessionConfig,
    acp: &crate::session::config::AcpConfig,
    tool: &str,
    explicit_override: Option<&str>,
) -> String {
    pick_acp_agent_name_with_default(
        registry,
        session,
        acp.resolved_default_agent(),
        tool,
        explicit_override,
    )
}

pub(crate) fn pick_acp_agent_name_with_default(
    registry: &AgentRegistry,
    session: &crate::session::config::SessionConfig,
    default_agent: &str,
    tool: &str,
    explicit_override: Option<&str>,
) -> String {
    if let Some(name) = pick_own_acp_agent_name(registry, session, tool, explicit_override) {
        return name;
    }
    let named = explicit_override
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(tool)
        .trim();
    if named == RETIRED_BUNDLED_AGENT {
        return named.to_string();
    }
    default_agent.to_string()
}

/// [`pick_acp_agent_name`] without the default agent: `None` when nothing configured or
/// registered serves `tool`.
pub(crate) fn pick_own_acp_agent_name(
    registry: &AgentRegistry,
    session: &crate::session::config::SessionConfig,
    tool: &str,
    explicit_override: Option<&str>,
) -> Option<String> {
    if let Some(name) = explicit_override.filter(|name| !name.is_empty()) {
        return Some(name.to_string());
    }
    if let Some(agent) = registry.builtin_row(tool) {
        return Some(agent.id.clone());
    }
    let custom_cmd = session
        .agent_acp_cmd
        .get(tool)
        .is_some_and(|cmd| AgentSpec::from_acp_cmd(tool, cmd).is_ok());
    if custom_cmd {
        return Some(tool.to_string());
    }
    if let Some(base) = registry.inherited_base(tool, &session.agent_detect_as) {
        return Some(base);
    }
    let agent = registry.for_tool(tool)?;
    // A spawn applies `agent_acp_cmd` and `agent_detect_as` to the id it is given, so
    // name the row by its tool when the user's entry for that id would send it elsewhere.
    let diverted = session.agent_acp_cmd.contains_key(&agent.id)
        || registry
            .inherited_base(&agent.id, &session.agent_detect_as)
            .is_some();
    Some(if diverted { tool } else { &agent.id }.to_string())
}

/// The model pinned for the agent `tool` spawns as, if any.
pub fn pinned_model_for_tool(
    config: &crate::session::config::Config,
    tool: &str,
    explicit_override: Option<&str>,
) -> Option<String> {
    let agent = pick_acp_agent_name(
        &AgentRegistry::with_defaults(),
        &config.session,
        &config.acp,
        tool,
        explicit_override,
    );
    config.acp.pinned_model_for(&agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acp_plugin(
        plugin_id: &str,
        tool: &str,
        acp_id: &str,
        aliases: &[&str],
        dir: &std::path::Path,
    ) -> crate::plugin::LoadedPlugin {
        crate::plugin::LoadedPlugin {
            manifest: toml::from_str(&acp_manifest(plugin_id, tool, acp_id, aliases)).unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: Some(dir.to_path_buf()),
            manifest_hash: String::new(),
            granted: true,
        }
    }

    fn acp_manifest(plugin_id: &str, tool: &str, acp_id: &str, aliases: &[&str]) -> String {
        let aliases = aliases
            .iter()
            .map(|a| format!("\"{a}\""))
            .collect::<Vec<_>>();
        format!(
            "id = \"{plugin_id}\"\nname = \"Acp\"\nversion = \"1.0.0\"\napi_version = 37\n\
             capabilities = [\"acp.agent.provide\"]\n\
             [[agent_integrations]]\ntool = \"{tool}\"\n\
             [agent_integrations.acp]\nid = \"{acp_id}\"\naliases = [{}]\n\
             display_name = \"Acp\"\nfailure_policy = \"refuse\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
             protocol_version = 2\nprimitive_schema_version = 4\n\
             [agent_integrations.acp.env]\nallowlist = [\"ZZ_KEY\", \"LD_PRELOAD\"]\n",
            aliases.join(", ")
        )
    }

    fn plugin_dir(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        crate::session::test_support::write_stub_adapter(&dir.join("bin"), "proxy");
        dir
    }

    fn registry_of(plugins: Vec<crate::plugin::LoadedPlugin>) -> AgentRegistry {
        AgentRegistry::with_snapshot(&crate::plugin::PluginRegistry::from_test_plugins(plugins))
    }

    /// The row carries the digest the user approved, never one re-read from disk, so a
    /// lock changed after approval no longer matches what the install checks. A launch runs
    /// the row it admitted: a change to anything the plugin declares for it, or to its grant,
    /// is a change, and another adapter binary is a row that is gone.
    #[test]
    fn plugin_adapter_carries_the_approved_digest_not_the_disk_one() {
        use crate::acp::adapter_lock::{inputs_digest, read_inputs};
        use aoe_plugin_api::agent_integration::{
            AcpAdapter, AcpDeclaration, AcpFailurePolicy, AgentIntegrationContribution,
        };
        type Change = &'static dyn Fn(&mut AgentIntegrationContribution);
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        std::fs::create_dir_all(dir.join("adapter")).unwrap();
        std::fs::write(dir.join("adapter/package.json"), "{}").unwrap();
        std::fs::write(dir.join("adapter/package-lock.json"), "{}").unwrap();
        let approved = inputs_digest(&read_inputs(&dir, "adapter").unwrap());
        std::fs::write(dir.join("adapter/package-lock.json"), "{\"changed\":1}").unwrap();
        crate::session::test_support::write_stub_adapter(&dir.join("bin"), "proxy-v2");
        let row = |grant: Option<&str>, change: Change| {
            let mut loaded = acp_plugin("acme.zeta", "zzzeta", "zeta-acp", &[], &dir);
            loaded.manifest.agent_integrations[0]
                .acp
                .as_mut()
                .unwrap()
                .adapter = Some(AcpAdapter {
                upstream_package: "@acme/zeta-acp".into(),
                upstream_pin: "2.1.0".into(),
                package_dir: "adapter".into(),
                binary: None,
                agent_cli: None,
            });
            change(&mut loaded.manifest.agent_integrations[0]);
            let mut plugins = crate::plugin::PluginRegistry::from_test_plugins(vec![loaded]);
            if let Some(grant) = grant {
                let digests = [("zeta-acp".to_string(), grant.to_string())].into();
                plugins = plugins.with_adapter_grant("acme.zeta", digests);
            }
            let registry = AgentRegistry::with_snapshot(&plugins);
            registry.resolved("zeta-acp").cloned().unwrap()
        };
        let on_disk = inputs_digest(&read_inputs(&dir, "adapter").unwrap());
        assert_ne!(approved, on_disk);
        let granted =
            |row: &ResolvedAcpAgent| row.spec.plugin_adapter.clone().unwrap().granted_digest;
        assert_eq!(granted(&row(None, &|_| {})), None);
        let admitted = row(Some(&approved), &|_| {});
        assert_eq!(granted(&admitted), Some(approved.clone()));
        assert!(row(Some(&approved), &|_| {}) == admitted);
        fn acp(entry: &mut AgentIntegrationContribution) -> &mut AcpDeclaration {
            entry.acp.as_mut().unwrap()
        }
        let changes: [Change; 7] = [
            &|e| acp(e).adapter.as_mut().unwrap().upstream_pin = "2.2.0".into(),
            &|e| acp(e).adapter_args = vec!["--v2".into()],
            &|e| acp(e).proxy.command = "bin/proxy-v2".into(),
            &|e| acp(e).failure_policy = AcpFailurePolicy::NeutralBoot,
            &|e| {
                acp(e).env.defaults.insert("ZZ_REGION".into(), "eu".into());
            },
            &|e| acp(e).env.allowlist.push("ZZ_OTHER".into()),
            &|e| e.profile = Some(Default::default()),
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let current = row(Some(&approved), change);
            assert!(
                current.same_plugin_row(&admitted) && current != admitted,
                "{index}"
            );
        }
        assert!(row(None, &|_| {}) != admitted);
        let other = row(Some(&approved), &|e| {
            acp(e).adapter.as_mut().unwrap().upstream_package = "@acme/other-acp".into();
        });
        assert!(!other.same_plugin_row(&admitted));
    }

    #[test]
    fn plugin_agent_launches_its_adapter_behind_the_declared_proxy() {
        use aoe_plugin_api::agent_integration::{AcpAdapter, AcpCompat, AcpFailurePolicy};
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let declared = |tool: &str, id: &str, plugin: &str| {
            let mut loaded = acp_plugin(plugin, tool, id, &[], &dir);
            let acp = loaded.manifest.agent_integrations[0].acp.as_mut().unwrap();
            acp.failure_policy = AcpFailurePolicy::NeutralBoot;
            acp.compat = Some(AcpCompat {
                expected_agent_name: Some("@acme/zeta-acp".into()),
                min_version: Some("2.0.0".into()),
                capability_min_versions: Default::default(),
            });
            acp.adapter = Some(AcpAdapter {
                upstream_package: "@acme/zeta-acp".into(),
                upstream_pin: "2.1.0".into(),
                package_dir: "adapter".into(),
                binary: None,
                agent_cli: None,
            });
            loaded
        };
        let registry = registry_of(vec![declared("zzzeta", "zeta-acp", "acme.zeta")]);
        let agent = registry.resolved("zeta-acp").unwrap();
        // The registry and launch command is the adapter; the proxy wraps it.
        assert_eq!(agent.spec.command, "zeta-acp");
        assert!(agent.spec.args.is_empty());
        let proxy = agent.proxy.as_ref().unwrap();
        assert!(proxy.command.ends_with("acme/bin/proxy"));
        assert_eq!(proxy.plugin_id, "acme.zeta");
        assert_eq!(proxy.display_name, "Acp");
        assert!(proxy.args.is_empty());
        assert_eq!(
            proxy.failure_policy,
            crate::acp::acp_client::ProxyFailurePolicy::NeutralBoot
        );
        assert_eq!(proxy.compat.agent_names, ["@acme/zeta-acp"]);
        assert_eq!(
            proxy.compat.min_version.as_ref().unwrap().to_string(),
            "2.0.0"
        );
        assert_eq!(
            proxy
                .adapter
                .as_ref()
                .unwrap()
                .min_version
                .as_ref()
                .unwrap()
                .to_string(),
            "2.0.0"
        );
        assert!(registry.resolved("claude").unwrap().proxy.is_none());

        // Without a declared adapter: the built-in adapter being taken over, else the tool name.
        let mut takeover = acp_plugin("aoe.takeover", "claude", "claude", &[], &dir);
        let declared = takeover.manifest.agent_integrations[0]
            .acp
            .as_mut()
            .unwrap();
        declared.adapter = None;
        declared.env = Default::default();
        let plain = acp_plugin("acme.plain", "zzplain", "plain", &[], &dir);
        let mut with_args = acp_plugin("acme.args", "zzargs", "args", &[], &dir);
        with_args.manifest.agent_integrations[0]
            .acp
            .as_mut()
            .unwrap()
            .adapter_args = vec!["agent".into(), "stdio".into()];
        let registry = registry_of(vec![takeover, plain, with_args]);
        assert_eq!(
            registry.resolved("claude").unwrap().spec.command,
            "claude-agent-acp"
        );
        // No compat table: the proxy keeps the built-in checks for the adapter command.
        let proxy = registry.resolved("claude").unwrap().proxy.as_ref().unwrap();
        assert!(proxy.adapter.is_none());
        // No env table: the built-in allowlist and defaults still apply.
        let env = &registry.resolved("claude").unwrap().env;
        assert!(env.allowlist.iter().any(|key| key == "ANTHROPIC_API_KEY"));
        assert!(env.defaults.contains_key("CLAUDE_CODE_THINKING_DISPLAY"));
        assert_eq!(registry.resolved("plain").unwrap().spec.command, "zzplain");
        assert!(registry.resolved("plain").unwrap().spec.args.is_empty());
        // Declared arguments follow the adapter command verbatim.
        let spec = &registry.resolved("args").unwrap().spec;
        assert_eq!(
            (spec.command.as_str(), spec.args.as_slice()),
            ("zzargs", &["agent".to_string(), "stdio".to_string()][..])
        );
    }

    #[test]
    fn plugin_agents_cannot_displace_builtins_without_the_reserved_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        // A plugin tool that is a built-in name, and an id that is a built-in id.
        let registry = registry_of(vec![
            acp_plugin("acme.one", "claude", "claude-next", &[], &dir),
            acp_plugin("acme.two", "opencode", "oc-next", &[], &dir),
            acp_plugin("aoe.three", "opencode", "oc-three", &[], &dir),
            acp_plugin("acme.four", "zzfour", "codex", &[], &dir),
            acp_plugin("acme.five", "zzfive", "five", &["claude-code"], &dir),
        ]);
        assert!(registry
            .agents
            .values()
            .all(|a| a.source == AcpAgentSource::Builtin));
        assert_eq!(registry.paired_agent("claude").unwrap().id, "claude");
        assert_eq!(registry.paired_agent("opencode").unwrap().id, "opencode");
        assert!(registry.paired_agent("zzfive").is_none());
        assert_eq!(registry.get("codex").unwrap().command, "codex-acp");

        let registry = registry_of(vec![acp_plugin(
            "aoe.claude",
            "claude",
            "claude",
            &["claude-code"],
            &dir,
        )]);
        let claude = registry.paired_agent("claude").unwrap();
        assert!(matches!(claude.source, AcpAgentSource::Plugin { .. }));
        assert_eq!(registry.resolved("claude-code").unwrap().id, "claude");
        assert!(!registry.agents.contains_key("claude-code"));

        // A takeover under another id would rekey the built-in's profile and pins.
        let registry = registry_of(vec![acp_plugin(
            "aoe.claude",
            "claude",
            "claude-next",
            &[],
            &dir,
        )]);
        assert!(registry
            .agents
            .values()
            .all(|a| a.source == AcpAgentSource::Builtin));
    }

    /// The bit follows the adapter a session launches, whichever name the session records, and
    /// the user's own command is not the plugin's adapter.
    #[test]
    fn a_declared_structured_fork_follows_the_row_a_session_launches() {
        use crate::session::fork::{configured_structured_fork_capable, structured_fork_capable};
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let row = |plugin: &str, tool: &str, id: &str, structured: Option<bool>| {
            let mut loaded = acp_plugin(plugin, tool, id, &[], &dir);
            if let Some(structured) = structured {
                let acp = loaded.manifest.agent_integrations[0].acp.as_mut();
                acp.unwrap().structured_fork = Some(structured);
            }
            registry_of(vec![loaded])
        };
        let zeta = row("acme.zeta", "zzzeta", "zeta-acp", Some(true));
        let mut session = crate::session::config::SessionConfig::default();
        for name in ["zzzeta", "zeta-acp"] {
            assert!(configured_structured_fork_capable(
                &zeta, name, None, &session
            ));
        }
        session
            .agent_acp_cmd
            .insert("zzzeta".into(), "my-adapter".into());
        assert!(!configured_structured_fork_capable(
            &zeta, "zzzeta", None, &session
        ));

        // A takeover that declares no fork keeps the bundled agent's.
        for (declared, forks) in [(None, true), (Some(false), false)] {
            let claude = row("aoe.claude", "claude", "claude", declared);
            for name in ["claude", "claude-code"] {
                assert_eq!(
                    structured_fork_capable(&claude, name, None),
                    forks,
                    "{name}"
                );
            }
        }
    }

    /// A takeover keeps the bundled answer unless it states its own; any other agent has none.
    #[test]
    fn transcript_shared_with_cli_is_inherited_only_by_a_silent_takeover() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        for (plugin, tool, declared, want) in [
            ("aoe.claude", "claude", None, true),
            ("aoe.claude", "claude", Some(false), false),
            ("acme.zz", "zzplain", None, false),
            ("acme.zz", "zzplain", Some(true), true),
        ] {
            let mut entry = acp_plugin(plugin, tool, tool, &[], &dir);
            let acp = entry.manifest.agent_integrations[0].acp.as_mut().unwrap();
            acp.transcript_shared_with_cli = declared;
            let registry = registry_of(vec![entry]);
            assert_eq!(
                registry.resolved(tool).unwrap().transcript_shared_with_cli,
                want,
                "{plugin} {declared:?}"
            );
            // Without a declared transcript layout the flag has no effect.
            assert_eq!(
                crate::agents::acp_transcript_cli_resumable(&registry, tool, tool),
                want && tool == "claude",
                "{plugin} {declared:?}"
            );
            // An unshared adapter's id must not replace the Terminal binding.
            let mut row = crate::session::Instance::new("row", "/w");
            row.tool = tool.into();
            let observed = crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/s".into()],
                configuration: vec![],
                cwd: "/w".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            let mut choice = row.conversation_state();
            choice.establish_acp_identity(
                "adapter",
                Some(&observed),
                false,
                false,
                Some(crate::agents::acp_transcript_cli_resumable(
                    &registry, tool, tool,
                )),
            );
            assert_eq!(
                choice.binding.is_some(),
                want && tool == "claude",
                "{plugin} {declared:?}"
            );
        }
        // The worker records no store under an alias, so there is nothing to resume from.
        let entry = acp_plugin("aoe.claude", "claude", "claude", &["claude-next"], &dir);
        let registry = registry_of(vec![entry]);
        assert!(!crate::agents::acp_transcript_cli_resumable(
            &registry,
            "claude",
            "claude-next"
        ));
    }

    #[test]
    fn a_community_plugin_cannot_claim_a_name_a_takeover_freed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let takeover = || acp_plugin("aoe.claude", "claude", "claude", &[], &dir);
        let community = || acp_plugin("acme.helper", "zzhelper", "claude", &[], &dir);
        for plugins in [vec![takeover(), community()], vec![community(), takeover()]] {
            let registry = registry_of(plugins);
            let claude = registry.resolved("claude").unwrap();
            assert!(matches!(claude.source, AcpAgentSource::Plugin { .. }));
            assert!(registry.resolved("zzhelper").is_none());
        }
    }

    #[test]
    fn an_unresolvable_refusing_takeover_does_not_fall_back_to_the_bundled_adapter() {
        use aoe_plugin_api::agent_integration::AcpFailurePolicy;
        let temp = tempfile::tempdir().unwrap();
        // The proxy binary is missing, so the declaration cannot resolve.
        let empty = temp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let session = crate::session::config::SessionConfig::default();
        for (policy, refused) in [
            (AcpFailurePolicy::Refuse, true),
            (AcpFailurePolicy::NeutralBoot, false),
        ] {
            let mut takeover = acp_plugin("aoe.claude", "claude", "claude", &[], &empty);
            takeover.manifest.agent_integrations[0]
                .acp
                .as_mut()
                .unwrap()
                .failure_policy = policy;
            let registry = registry_of(vec![takeover]);
            for name in ["claude", "claude-code"] {
                let got = registry.resolve_spec(name, &session);
                assert_eq!(got.is_err(), refused, "{name} {policy:?}");
                if refused {
                    assert!(got.unwrap_err().contains("cannot launch"), "{name}");
                }
            }
        }
    }

    /// Its proxy or adapter lock changed since the approval, so neither the proxy nor the bare adapter may run.
    #[test]
    #[serial_test::serial]
    fn an_edited_refusing_takeover_does_not_fall_back_to_the_bundled_adapter() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let plugins = crate::plugin::plugins_dir().unwrap();
        let dir = plugin_dir(&plugins, "aoe.claude");
        let index = plugins.join("featured.toml");
        let _index = crate::session::test_support::EnvGuard::set(&[(
            "AOE_FEATURED_INDEX_PATH",
            index.as_os_str(),
        )]);
        let session = crate::session::config::SessionConfig::default();
        let resolve = |name: &str| {
            AgentRegistry::with_snapshot(&crate::plugin::registry()).resolve_spec(name, &session)
        };
        // A featured plugin loses its pin with the edit. One that claims another built-in's name
        // never replaced the adapter, so its edit changes nothing.
        for (featured, aliases) in [
            (false, &["claude-alias"][..]),
            (true, &[]),
            (false, &["codex"]),
        ] {
            let approved = aliases != ["codex"];
            crate::session::test_support::write_stub_adapter(&dir.join("bin"), "proxy");
            // The loader rejects a manifest that forwards a reserved variable.
            let manifest = acp_manifest("aoe.claude", "claude", "claude", aliases)
                .replace(", \"LD_PRELOAD\"", "");
            std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
            let hash = aoe_plugin_api::integrity::tree_hash(&dir).unwrap();
            std::fs::write(
                &index,
                format!("[plugins.\"aoe.claude\"]\nsource = \"gh:acme/claude\"\nversions = {{ \"1.0.0\" = \"{hash}\" }}\n"),
            )
            .unwrap();
            crate::session::test_support::install_agent_plugin("aoe.claude", &manifest);
            crate::session::update_config(|config| {
                config.plugins.get_mut("aoe.claude").unwrap().dev = !featured;
            })
            .unwrap();
            crate::plugin::reload_registry();
            let proxy = resolve("claude").unwrap().unwrap().proxy;
            assert_eq!(proxy.is_some(), approved, "{featured} {aliases:?}");
            if let Some(proxy) = proxy {
                use crate::plugin::run_files::check_approved_proxy;
                check_approved_proxy("aoe.claude", &proxy.command).unwrap();
                assert!(check_approved_proxy("aoe.claude", "/bin/false").is_err());
            }

            // An edited proxy, then only an adapter lock that is not the approved one.
            for lock_only in [false, true] {
                std::fs::write(dir.join("bin/proxy"), if lock_only { "" } else { "edited" })
                    .unwrap();
                if lock_only {
                    crate::session::update_config(|config| {
                        let plugin = config.plugins.get_mut("aoe.claude").unwrap();
                        plugin.grant.as_mut().unwrap().adapter_digests =
                            [("claude".into(), "sha256:stale".into())].into();
                    })
                    .unwrap();
                }
                crate::plugin::reload_registry();
                for name in ["claude", "claude-code"].iter().chain(aliases) {
                    let refused = resolve(name).is_err_and(|error| error.contains("changed since"));
                    assert_eq!(
                        refused, approved,
                        "{name} {featured} {aliases:?} {lock_only}"
                    );
                }
            }
        }
    }

    /// Two plugins that claim one tool replaced nothing, so edits to both block nothing.
    #[test]
    #[serial_test::serial]
    fn edited_rivals_leave_the_bundled_adapter_available() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        let plugins = crate::plugin::plugins_dir().unwrap();
        let dirs = ["aoe.claude", "aoe.rival"].map(|id| {
            let dir = plugin_dir(&plugins, id);
            let manifest =
                acp_manifest(id, "claude", "claude", &[]).replace(", \"LD_PRELOAD\"", "");
            crate::session::test_support::install_agent_plugin(id, &manifest);
            dir
        });
        let session = crate::session::config::SessionConfig::default();
        for edited in 0..=2 {
            for dir in &dirs[..edited] {
                std::fs::write(dir.join("bin/proxy"), "edited").unwrap();
            }
            crate::plugin::reload_registry();
            let registry = crate::plugin::registry();
            assert_eq!(registry.edited().count(), edited);
            let launch = AgentRegistry::with_snapshot(&registry).resolve_spec("claude", &session);
            // With one edited, the other is the only claim left.
            let proxied = launch.unwrap().unwrap().proxy.is_some();
            assert_eq!(proxied, edited == 1, "{edited}");
        }
    }

    #[test]
    fn plugin_vs_plugin_collisions_drop_both_sides() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        for (a, b) in [
            (("zza", "same", &[][..]), ("zzb", "same", &[][..])),
            (
                ("zza", "one", &["shared"][..]),
                ("zzb", "two", &["shared"][..]),
            ),
            (("zza", "one", &[][..]), ("zza", "two", &[][..])),
            (("zza", "one", &["zzzeta"][..]), ("zzb", "zzzeta", &[][..])),
        ] {
            let registry = registry_of(vec![
                acp_plugin("acme.a", a.0, a.1, a.2, &dir),
                acp_plugin("acme.b", b.0, b.1, b.2, &dir),
                acp_plugin("acme.c", "zzc", "ok", &[], &dir),
            ]);
            let plugin_ids: Vec<_> = registry
                .agents
                .values()
                .filter(|agent| agent.source != AcpAgentSource::Builtin)
                .map(|agent| agent.id.as_str())
                .collect();
            assert_eq!(plugin_ids, ["ok"], "{a:?} {b:?}");
        }
    }

    #[test]
    fn unapproved_or_unresolvable_plugin_agents_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let mut disabled = acp_plugin("acme.off", "zzoff", "off", &[], &dir);
        disabled.enabled = false;
        let mut ungranted = acp_plugin("acme.ungranted", "zzun", "ungranted", &[], &dir);
        ungranted.granted = false;
        let mut no_dir = acp_plugin("acme.nodir", "zznd", "nodir", &[], &dir);
        no_dir.dir = None;
        let mut missing = acp_plugin("acme.missing", "zzms", "missing", &[], &dir);
        missing.dir = Some(temp.path().join("nowhere"));
        let registry = registry_of(vec![disabled, ungranted, no_dir, missing]);
        assert!(registry
            .agents
            .values()
            .all(|a| a.source == AcpAgentSource::Builtin));

        #[cfg(unix)]
        {
            let outside = temp.path().join("outside");
            std::fs::write(&outside, "").unwrap();
            let escape = plugin_dir(temp.path(), "escape");
            std::fs::remove_file(escape.join("bin/proxy")).unwrap();
            std::os::unix::fs::symlink(&outside, escape.join("bin/proxy")).unwrap();
            let registry = registry_of(vec![acp_plugin("acme.esc", "zzesc", "esc", &[], &escape)]);
            assert!(registry.get("esc").is_none());
        }
    }

    #[test]
    fn a_plugin_never_shadows_a_name_the_user_configured() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let registry = registry_of(vec![
            acp_plugin("acme.zeta", "zzzeta", "zeta-acp", &["zeta-cli"], &dir),
            acp_plugin("acme.mine", "zzmine", "mine", &[], &dir),
        ]);
        let session = crate::session::config::SessionConfig {
            agent_acp_cmd: [
                ("cursor".to_string(), "my-cursor acp".to_string()),
                ("zeta-cli".to_string(), "my-zeta acp".to_string()),
                ("zzzeta".to_string(), "my-zzzeta".to_string()),
            ]
            .into(),
            agent_detect_as: [
                ("mine".to_string(), "claude".to_string()),
                ("wrapper".to_string(), "zeta-acp".to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let acp = crate::session::config::AcpConfig::default();

        for (tool, want) in [
            // The user's command for the tool outranks the plugin paired to it.
            ("zzzeta", "zzzeta"),
            ("mine", "claude"),
            ("zzmine", "zzmine"),
            ("claude", "claude"),
        ] {
            assert_eq!(
                pick_acp_agent_name(&registry, &session, &acp, tool, None),
                want,
                "{tool}"
            );
        }
        // The picked name launches the plugin row, not the base the user mapped its id to.
        let picked = pick_acp_agent_name(&registry, &session, &acp, "zzmine", None);
        let launched = registry.resolve_spec(&picked, &session).unwrap().unwrap();
        assert_eq!(launched.spec.command, "zzmine");
        assert!(launched.proxy.is_some());
        // Without the user's config the plugin answers.
        let bare = crate::session::config::SessionConfig::default();
        assert_eq!(
            pick_acp_agent_name(&registry, &bare, &acp, "zzzeta", None),
            "zeta-acp"
        );

        // (name, command, from the registry, carries the plugin proxy)
        for (name, command, from_registry, proxied) in [
            ("zeta-cli", "my-zeta", false, false),
            ("mine", "claude-agent-acp", true, false),
            ("wrapper", "zzzeta", true, true),
            ("zeta-acp", "zzzeta", true, true),
            ("zzmine", "zzmine", true, true),
            ("claude", "claude-agent-acp", true, false),
        ] {
            let got = registry.resolve_spec(name, &session).unwrap().unwrap();
            assert_eq!(got.spec.command, command, "{name}");
            assert_eq!(got.from_registry, from_registry, "{name}");
            assert_eq!(got.proxy.is_some(), proxied, "{name}");
        }
        for (name, shown) in [
            ("claude", "Claude Code"),
            ("zeta-acp", "Acp"),
            ("zzmine", "Acp"),
            ("zeta-cli", "zeta-cli"),
            ("cursor", "Cursor"),
            ("wrapper", "wrapper"),
            ("nope", "nope"),
        ] {
            assert_eq!(registry.display_name(name, &session), shown, "{name}");
        }
        assert_eq!(registry.display_name("zeta-cli", &bare), "Acp");
        assert_eq!(
            registry.distinct_display_names(&["claude", "claude-code", "codex"], &bare),
            ["Claude Code (claude)", "Claude Code (claude-code)", "Codex"]
        );
        let mut copy = registry.clone();
        copy.agents.get_mut("zeta-acp").unwrap().display_name = "Claude Code (claude)".into();
        copy.agents.get_mut("codex").unwrap().display_name =
            "Claude Code (claude) (zeta-acp)".into();
        assert_eq!(
            copy.distinct_display_names(&["claude", "claude-code", "zeta-acp", "codex"], &bare)
                [2..],
            [
                "Claude Code (claude) (zeta-acp)",
                "Claude Code (claude) (zeta-acp) (codex)"
            ]
        );
        assert!(registry.resolve_spec("nope", &session).unwrap().is_none());
    }

    #[test]
    fn a_takeover_keeps_answering_to_the_persisted_builtin_names() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(temp.path(), "acme");
        let session = crate::session::config::SessionConfig::default();
        for (aliases, expected_alias) in [(&[][..], false), (&["claude-code"][..], true)] {
            let registry = registry_of(vec![acp_plugin(
                "aoe.claude",
                "claude",
                "claude",
                aliases,
                &dir,
            )]);
            // Only a declared alias is the plugin's; otherwise the legacy name follows the tool.
            let declared = registry
                .agents
                .values()
                .any(|agent| agent.aliases.iter().any(|a| a == "claude-code"));
            assert_eq!(declared, expected_alias);
            for name in ["claude", "claude-code"] {
                assert_eq!(
                    registry.get(name).unwrap().command,
                    "claude-agent-acp",
                    "{name}"
                );
                assert_eq!(registry.for_tool(name).unwrap().id, "claude", "{name}");
                let got = registry.resolve_spec(name, &session).unwrap().unwrap();
                assert!(got.from_registry && got.proxy.is_some(), "{name}");
                assert_eq!(registry.display_name(name, &session), "Acp", "{name}");
            }
            let row = registry.resolved("claude").unwrap();
            assert!(row.launch_names().any(|a| a == "claude-code"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_tool_without_an_acp_row_shows_its_declared_name_unless_the_user_shadows_it() {
        use crate::acp::agent_profiles::Launched;
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::test_support::install_agent_plugin(
            "acme.runner",
            "id = \"acme.runner\"\nname = \"Runner\"\nversion = \"1.0.0\"\napi_version = 74\n\
             [[agent_integrations]]\ntool = \"zzrunner\"\ndisplay_name = \"Zz Runner\"\n\
             command = \"zzrunner\"\n",
        );
        // The same kind of tool, but with an ACP row for the user's command to replace.
        let id = "acme.zzacp";
        plugin_dir(&crate::plugin::plugins_dir().unwrap(), id);
        let manifest = acp_manifest(id, "zzacp", "zzacp-acp", &[])
            .replace(", \"LD_PRELOAD\"", "")
            .replace(
                "tool = \"zzacp\"\n",
                "tool = \"zzacp\"\ndisplay_name = \"Zz Acp\"\ncommand = \"zzacp\"\n",
            );
        crate::session::test_support::install_agent_plugin(id, &manifest);
        let registry = AgentRegistry::with_snapshot(&crate::plugin::registry());
        assert!(registry.for_tool("zzacp").is_some());
        let label = tool_label(&Default::default(), "zzacp");
        assert_eq!(label.as_deref(), Some("Zz Acp"));
        let plain = crate::session::config::SessionConfig::default();
        let mut own = plain.clone();
        own.agent_acp_cmd
            .insert("zzrunner".into(), "zzrunner acp".into());
        own.agent_acp_cmd.insert("zzacp".into(), "zzacp acp".into());
        let mut custom = plain.clone();
        custom
            .custom_agents
            .insert("zzrunner".into(), "my-runner".into());
        let mut detect = plain.clone();
        detect
            .agent_detect_as
            .insert("zzacp".into(), "codex".into());
        assert_eq!(
            Launched::of(&registry, &detect, "zzacp"),
            Launched::OwnCommand
        );
        for (tool, session, shown) in [
            ("zzrunner", &plain, "Zz Runner"),
            ("zzrunner", &custom, "zzrunner"),
            ("zzrunner", &own, "Zz Runner"),
            ("zzacp", &own, "zzacp"),
            ("zzacp", &detect, "zzacp"),
        ] {
            assert_eq!(registry.display_name(tool, session), shown, "{tool}");
        }
    }

    #[test]
    fn pick_acp_agent_name_resolves_the_agent_a_spawn_runs() {
        let registry = AgentRegistry::with_defaults();
        let session = crate::session::config::SessionConfig {
            agent_detect_as: [
                ("my-claude".to_string(), "claude".to_string()),
                ("my-cursor".to_string(), "cursor".to_string()),
                ("bad-sp".to_string(), "claude".to_string()),
            ]
            .into(),
            agent_acp_cmd: [
                ("oc-sp".to_string(), "ocp run sp acp".to_string()),
                ("bad-sp".to_string(), String::new()),
            ]
            .into(),
            ..Default::default()
        };
        let acp = crate::session::config::AcpConfig {
            default_agent: Some("opencode".into()),
            ..Default::default()
        };

        for (tool, explicit, want) in [
            ("claude", Some("gemini"), "gemini"),
            ("claude", Some(""), "claude"),
            ("opencode", None, "opencode"),
            ("oc-sp", None, "oc-sp"),
            ("my-claude", None, "claude"),
            ("my-cursor", None, "opencode"),
            ("claude", None, "claude"),
            ("unknown", None, "opencode"),
            ("bad-sp", None, "claude"),
            ("aoe-agent", None, "aoe-agent"),
            ("claude", Some("aoe-agent"), "aoe-agent"),
        ] {
            let with_config = pick_acp_agent_name(&registry, &session, &acp, tool, explicit);
            assert_eq!(with_config, want, "{tool} / {explicit:?}");
            assert_eq!(
                pick_acp_agent_name_with_default(
                    &registry,
                    &session,
                    acp.resolved_default_agent(),
                    tool,
                    explicit,
                ),
                want,
                "{tool} / {explicit:?}"
            );
        }

        // Copilot has a Terminal definition but no adapter of its own, so it launches Pi's.
        let copilot_as_pi = HashMap::from([
            ("copilot".to_string(), "pi".to_string()),
            ("claude".to_string(), "pi".to_string()),
        ]);
        let own_copilot_acp = HashMap::from([("copilot".to_string(), "copilot-acp".to_string())]);
        for (agent, view, acp_cmd, always) in [
            (
                "copilot",
                crate::session::View::Structured,
                &HashMap::new(),
                true,
            ),
            (
                "copilot",
                crate::session::View::Terminal,
                &HashMap::new(),
                false,
            ),
            (
                "copilot",
                crate::session::View::Structured,
                &own_copilot_acp,
                false,
            ),
            (
                "claude",
                crate::session::View::Structured,
                &HashMap::new(),
                false,
            ),
        ] {
            assert_eq!(
                runs_always_yolo(agent, view, acp_cmd, &copilot_as_pi),
                always,
                "{agent} / {view:?}"
            );
        }

        let detect_as: HashMap<String, String> = [
            ("lenovo-claude", "claude"),
            ("work-codex", "codex"),
            // A terminal-only base has no adapter.
            ("my-cursor", "cursor"),
            // A base that is itself a custom name is not followed.
            ("chain", "lenovo-claude"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (tool, expected) in [
            ("lenovo-claude", Some("claude")),
            ("work-codex", Some("codex")),
            ("my-cursor", None),
            ("chain", None),
            ("unmapped", None),
        ] {
            assert_eq!(
                inherited_acp_base(tool, &detect_as).as_deref(),
                expected,
                "{tool}"
            );
        }
    }
}
