//! Secure provider-native session reports and identity-checked tmux replies.

use std::{
    collections::{HashMap, HashSet},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use aoe_plugin_api::agent_integration::{
    AcpDeclaration, AcpDigestSource, AcpEnv, AcpFailurePolicy, AgentHookStatus,
    AgentIntegrationContribution, AgentKeyDeclaration, AgentProfileDeclaration, AgentProvider,
    AgentResumeDeclaration, AgentTrustValue, AgentYoloDeclaration,
};
use aoe_plugin_api::agent_integration::{
    AgentIntegrationPrompt, AgentIntegrationReply, AgentIntegrationResponse,
    AgentIntegrationSnapshot, AgentIntegrationStatus, IntegrationApprovalChoice,
};

use super::RwLockSafe;
use crate::{hooks::dir_guard, session::Instance};

const MAX_REPORT_BYTES: usize = 64 * 1024;
const REPORT_MAX_AGE: Duration = Duration::from_secs(15);

fn provider<'a>(
    registry: &'a super::PluginRegistry,
    tool: &str,
) -> Result<Option<&'a super::LoadedPlugin>> {
    let mut matches = registry.active().filter(|plugin| {
        plugin
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability.as_str() == "session.integration")
            && plugin
                .manifest
                .agent_integrations
                .iter()
                .any(|entry| entry.tool == tool)
    });
    let selected = matches.next();
    ensure!(
        matches.next().is_none(),
        "multiple approved integrations claim {tool}"
    );
    Ok(selected)
}

/// Collisions already reported for a `(plugin, tool)`, so the reserved-name
/// warning fires once per process rather than on every catalog lookup.
static RESERVED_WARNED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(String, String)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Tools already reported as ambiguously claimed, so poll-time lookups warn
/// once per process rather than on every tick.
static AMBIGUOUS_WARNED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// An ambiguity is a configuration fault with no report to read, so a session
/// it affects stays plugin-owned `Unknown`; say which name collided.
fn warn_ambiguous(tool: &str, error: &anyhow::Error) {
    let mut warned = AMBIGUOUS_WARNED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if warned.insert(tool.to_owned()) {
        tracing::warn!(target: "plugin.agents", %tool, %error,
            "approved integrations claim this tool ambiguously; leaving its status to pane rules");
    }
}

/// The versions already reported per tool, so the warning fires once per
/// `(tool, version)` while report-controlled strings stay bounded per tool.
const UNSUPPORTED_WARNED_PER_TOOL: usize = 8;
static UNSUPPORTED_WARNED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn warn_unsupported_provider(tool: &str, version: &str, declared: &[String]) {
    // The provider wrote this string, so keep control characters out of the log.
    let version = version.escape_default().to_string();
    let mut warned = UNSUPPORTED_WARNED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let seen = warned.entry(tool.to_owned()).or_default();
    if seen.contains(&version) || seen.len() >= UNSUPPORTED_WARNED_PER_TOOL {
        return;
    }
    seen.push(version.clone());
    tracing::warn!(target: "plugin.agents", %tool, %version, supported = %declared.join(" or "),
        "provider integration reports a version its declaration does not support; leaving status to pane detection");
}

/// Sessions already reported for each unusable-report kind, so the poll-time
/// lookup warns once per tick loop rather than on every tick.
static REPORT_FAILURES_WARNED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(String, String, ReportFailureKind)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Past this many remembered sessions the set is cleared, so a long-lived
/// daemon bounds it while a live session at worst repeats one warning.
const REPORT_FAILURES_WARNED_MAX: usize = 1024;

/// True when `key` is new. A full set is cleared only for a new key, so
/// revisiting known keys never logs again.
fn first_sighting<K: Eq + std::hash::Hash>(
    seen: &mut std::collections::HashSet<K>,
    key: K,
    max: usize,
) -> bool {
    if seen.contains(&key) {
        return false;
    }
    if seen.len() >= max {
        seen.clear();
    }
    seen.insert(key)
}

/// An unusable report is an owned `Unknown` whichever kind it is, so the only
/// thing that distinguishes them is what the operator should do next. Keyed per
/// session: a later session failing the same way is a separate event and still
/// logs.
fn warn_unusable_report(instance_id: &str, tool: &str, failure: &ReportFailure) {
    let mut warned = REPORT_FAILURES_WARNED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !first_sighting(
        &mut warned,
        (instance_id.to_owned(), tool.to_owned(), failure.kind),
        REPORT_FAILURES_WARNED_MAX,
    ) {
        return;
    }
    tracing::warn!(
        target: "plugin.agents",
        %instance_id,
        %tool,
        kind = failure.kind.label(),
        detail = %failure.detail,
        fix = failure.kind.remedy(),
        "provider integration report unusable; leaving the session to its owned status"
    );
}

const NAME_COLLISION: &str = "tool name contains a built-in name or alias";

fn warn_reserved(plugin: &str, tool: &str, builtin: &str, reason: &str) {
    let mut warned = RESERVED_WARNED
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if warned.insert((plugin.to_owned(), tool.to_owned())) {
        tracing::warn!(target: "plugin.agents", %plugin, %tool, %builtin, %reason,
            "plugin agent declaration dropped to preserve built-in precedence");
    }
}

/// The built-in a plugin tool name collides with. A bundled fallback's own name
/// is open to takeover; names that merely contain it stay reserved.
fn reserved_builtin(tool: &str) -> Option<&'static str> {
    if tool.trim() == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT {
        return Some(crate::acp::agent_registry::RETIRED_BUNDLED_AGENT);
    }
    crate::agents::resolve_builtin_tool_name(tool)
        .filter(|_| !super::bundled_agents::contains(tool))
}

/// Whether `entry` is a complete launch declaration for a bundled fallback's tool.
fn claims_bundled(entry: &AgentIntegrationContribution) -> bool {
    super::bundled_agents::contains(&entry.tool)
        && entry.launch.is_some()
        && entry.command.is_some()
}

/// An omitted `transcript` is the fallback's: stores declared before it existed stay valid.
fn matches_bundled_store(entry: &AgentIntegrationContribution) -> bool {
    let Some(declared) = &entry.store else {
        return true;
    };
    super::bundled_agents::definition(&entry.tool)
        .and_then(|fallback| fallback.native_store)
        .is_some_and(|bundled| {
            let mut declared = declared.clone();
            if declared.transcript.is_none() {
                declared.transcript.clone_from(&bundled.transcript);
            }
            declared == *bundled
        })
}

/// Whether `entry`'s `store` is refused: only a reserved-namespace takeover of a
/// bundled tool may declare one, and it must equal the fallback's.
fn store_refused(plugin: &super::LoadedPlugin, entry: &AgentIntegrationContribution) -> bool {
    if entry.store.is_none() {
        return false;
    }
    let allowed = plugin.manifest.id.is_reserved_namespace() && matches_bundled_store(entry);
    if !allowed {
        warn_reserved(
            plugin.id(),
            &entry.tool,
            &entry.tool,
            "a store is only allowed on a reserved-namespace takeover and must equal the bundled fallback's",
        );
    }
    !allowed
}

/// Whether `entry` of an active `plugin` is a usable launch declaration. A
/// bundled fallback is replaced only by a reserved-namespace API 21 launch
/// declaration for its exact tool name; every other name is unrestricted.
fn launch_declaration_applies(
    plugin: &super::LoadedPlugin,
    entry: &AgentIntegrationContribution,
) -> bool {
    if store_refused(plugin, entry) {
        return false;
    }
    if !super::bundled_agents::contains(&entry.tool) {
        return true;
    }
    if plugin.manifest.api_version < 21 || !claims_bundled(entry) {
        return false;
    }
    if !plugin.manifest.id.is_reserved_namespace() {
        warn_reserved(
            plugin.id(),
            &entry.tool,
            &entry.tool,
            "only plugin ids in the reserved aoe.* or agent-of-empires.* namespace can replace a bundled fallback",
        );
        return false;
    }
    true
}

/// Whether `entry`'s `acp` part of an active `plugin` may provide its tool's ACP agent.
/// Built-in tool names stay reserved; a bundled fallback's own name is open only to a
/// reserved-namespace plugin, as for launch declarations.
pub(crate) fn acp_declaration_applies(
    plugin: &super::LoadedPlugin,
    entry: &AgentIntegrationContribution,
) -> bool {
    if store_refused(plugin, entry) {
        return false;
    }
    let (reserved, reason) = if super::bundled_agents::contains(&entry.tool) {
        (
            (!plugin.manifest.id.is_reserved_namespace()).then_some(entry.tool.as_str()),
            "only plugin ids in the reserved aoe.* or agent-of-empires.* namespace can replace a bundled fallback",
        )
    } else {
        (reserved_builtin(&entry.tool), NAME_COLLISION)
    };
    if let Some(builtin) = reserved {
        warn_reserved(plugin.id(), &entry.tool, builtin, reason);
    }
    reserved.is_none() && takeover_keeps_builtin_id(entry)
}

/// A takeover of a bundled tool keeps the built-in id, because sessions, profiles and pins
/// key on it. An `acp` table on any other tool is not a takeover.
pub(crate) fn takeover_keeps_builtin_id(entry: &AgentIntegrationContribution) -> bool {
    let id_differs = entry.acp.as_ref().is_some_and(|acp| acp.id != entry.tool);
    let ok = !(super::bundled_agents::contains(&entry.tool) && id_differs);
    if !ok {
        tracing::warn!(target: "plugin.agents", tool = %entry.tool,
            "a takeover of a bundled agent must use the tool name as its acp id; ignoring it");
    }
    ok
}

/// An active plugin-provided agent that does not collide with a built-in or custom agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginAgent<'a> {
    pub plugin: &'a str,
    pub tool: &'a str,
    pub command: &'a str,
    pub display_name: &'a str,
    pub icon: Option<&'a str>,
}

fn unique_candidates<'a, 'b, 'c>(
    candidates: impl IntoIterator<Item = PluginAgent<'a>>,
    builtin_names: impl IntoIterator<Item = &'b str>,
    custom_names: impl IntoIterator<Item = &'c str>,
) -> Vec<PluginAgent<'a>> {
    let mut candidate_counts = HashMap::<&str, usize>::new();
    let candidates: Vec<_> = candidates.into_iter().collect();
    for candidate in &candidates {
        *candidate_counts.entry(candidate.tool).or_default() += 1;
    }
    for name in builtin_names {
        candidate_counts.remove(name);
    }
    for name in custom_names {
        candidate_counts.remove(name);
    }
    for candidate in &candidates {
        if let Some(builtin) = reserved_builtin(candidate.tool) {
            warn_reserved(candidate.plugin, candidate.tool, builtin, NAME_COLLISION);
            candidate_counts.remove(candidate.tool);
        }
    }
    candidates
        .into_iter()
        .filter(|candidate| candidate_counts.get(candidate.tool) == Some(&1))
        .collect()
}

/// Catalog unique plugin launch commands after built-in and custom agents take precedence.
pub fn catalog<'a, 'b, 'c>(
    registry: &'a super::PluginRegistry,
    builtin_names: impl IntoIterator<Item = &'b str>,
    custom_names: impl IntoIterator<Item = &'c str>,
) -> Vec<PluginAgent<'a>> {
    unique_candidates(
        plugin_agents(registry.active()),
        builtin_names,
        custom_names,
    )
}

/// [`catalog`] as it would be without the hold [`super::LoadedPlugin::held_by_remote`] describes.
fn lifted_catalog<'a, 'b, 'c>(
    registry: &'a super::PluginRegistry,
    builtin_names: impl IntoIterator<Item = &'b str>,
    custom_names: impl IntoIterator<Item = &'c str>,
) -> Vec<PluginAgent<'a>> {
    let lifted = registry
        .all()
        .iter()
        .filter(|plugin| plugin.active() || plugin.held_by_remote());
    unique_candidates(plugin_agents(lifted), builtin_names, custom_names)
}

fn held_by_remote(registry: &super::PluginRegistry, agent: &PluginAgent<'_>) -> bool {
    registry
        .get(agent.plugin)
        .is_some_and(super::LoadedPlugin::held_by_remote)
}

/// The held agents lifting the hold would make runnable, so a tool an active plugin also
/// declares, which would then collide, is left out.
pub fn remote_held_catalog<'a, 'b, 'c>(
    registry: &'a super::PluginRegistry,
    builtin_names: impl IntoIterator<Item = &'b str>,
    custom_names: impl IntoIterator<Item = &'c str>,
) -> Vec<PluginAgent<'a>> {
    let mut agents = lifted_catalog(registry, builtin_names, custom_names);
    agents.retain(|agent| held_by_remote(registry, agent));
    agents
}

/// Why `agent` cannot run here, for a create that names it and for the agent list.
pub fn remote_held_reason(agent: &PluginAgent<'_>) -> String {
    // Only a featured-verified release may claim a reserved id, so `--dev` is its only install.
    let reserved =
        aoe_plugin_api::PluginId::new(agent.plugin).is_ok_and(|id| id.is_reserved_namespace());
    format!(
        "{} comes from dev plugin {}, which stays inactive while this Daemon is exposed with \
         `aoe serve --remote`. Restart the Daemon without --remote{}.",
        agent.tool,
        agent.plugin,
        if reserved {
            ""
        } else {
            ", or install the plugin without --dev"
        }
    )
}

fn plugin_agents<'a>(
    plugins: impl Iterator<Item = &'a super::LoadedPlugin>,
) -> impl Iterator<Item = PluginAgent<'a>> {
    plugins.flat_map(|plugin| {
        plugin
            .manifest
            .agent_integrations
            .iter()
            .filter(move |entry| launch_declaration_applies(plugin, entry))
            .filter_map(move |entry| {
                entry.command.as_deref().map(|command| PluginAgent {
                    plugin: plugin.id(),
                    tool: entry.tool.as_str(),
                    command,
                    display_name: entry.display_name.as_deref().unwrap_or(&entry.tool),
                    icon: entry.icon.as_deref(),
                })
            })
    })
}

/// The plugin tool `command` names: a tool's own name wins over another tool's command or alias.
/// `Err` carries the reason when that tool is held by remote exposure, and only when `command`
/// would mean it with the hold lifted, so following the reason always selects it.
pub fn resolve_declared_tool<'a>(
    registry: &super::PluginRegistry,
    command: &str,
    custom_names: impl IntoIterator<Item = &'a str> + Clone,
) -> Result<String, Option<String>> {
    resolve_declared(registry, command, custom_names, false)
}

/// As [`resolve_declared_tool`], but `name` must be a tool name or launch alias, not a command.
pub fn resolve_declared_name<'a>(
    registry: &super::PluginRegistry,
    name: &str,
    custom_names: impl IntoIterator<Item = &'a str> + Clone,
) -> Result<String, Option<String>> {
    resolve_declared(registry, name.trim(), custom_names, true)
}

fn resolve_declared<'a>(
    registry: &super::PluginRegistry,
    command: &str,
    custom_names: impl IntoIterator<Item = &'a str> + Clone,
    exact: bool,
) -> Result<String, Option<String>> {
    let builtins = crate::agents::builtin_tool_names;
    let active = catalog(registry, builtins(), custom_names.clone());
    let lifted = lifted_catalog(registry, builtins(), custom_names);
    let named = |agents: &[PluginAgent<'_>]| agents.iter().any(|agent| agent.tool == command);
    if named(&active) {
        return Ok(command.to_owned());
    }
    if !named(&lifted) {
        if let Some(agent) = resolve_among(registry, active, command, exact) {
            return Ok(agent.tool.to_owned());
        }
    }
    Err(resolve_among(registry, lifted, command, exact)
        .filter(|agent| held_by_remote(registry, agent))
        .map(|agent| remote_held_reason(&agent)))
}

/// The basename of the executable `command` runs, past any `NAME=value` words.
pub fn command_executable(command: &str) -> Option<String> {
    let words = shell_words::split(command).ok()?;
    let executable = words.iter().find(|word| {
        !word
            .split_once('=')
            .is_some_and(|(key, _)| crate::session::environment::is_valid_env_key(key))
    })?;
    Some(
        std::path::Path::new(executable)
            .file_name()?
            .to_str()?
            .to_owned(),
    )
}

fn resolve_among<'r>(
    registry: &'r super::PluginRegistry,
    candidates: Vec<PluginAgent<'r>>,
    command: &str,
    exact: bool,
) -> Option<PluginAgent<'r>> {
    if let Some(named) = candidates.iter().find(|agent| agent.tool == command) {
        return Some(*named);
    }
    let executable;
    let basename = if exact {
        command
    } else {
        executable = command_executable(command)?;
        executable.as_str()
    };
    let mut best: Option<(PluginAgent<'r>, usize)> = None;
    let mut ambiguous = false;
    for candidate in candidates {
        let plugin = registry.get(candidate.plugin)?;
        let entry = plugin
            .manifest
            .agent_integrations
            .iter()
            .find(|entry| entry.tool == candidate.tool)?;
        let declared_executable =
            aoe_plugin_api::agent_integration::launch_prefix(candidate.command)
                .and_then(|(prefix, _)| prefix.last().copied())
                .and_then(|binary| std::path::Path::new(binary).file_name())
                .and_then(|name| name.to_str());
        let aliases = entry
            .launch
            .iter()
            .flat_map(|launch| launch.aliases.iter().map(String::as_str));
        for token in std::iter::once(candidate.tool)
            .chain(declared_executable.filter(|_| !exact))
            .chain(aliases)
        {
            if !basename.eq_ignore_ascii_case(token) {
                continue;
            }
            match best {
                None => {
                    best = Some((candidate, token.len()));
                    ambiguous = false;
                }
                Some((_, length)) if token.len() > length => {
                    best = Some((candidate, token.len()));
                    ambiguous = false;
                }
                Some((agent, length)) if token.len() == length && agent.tool != candidate.tool => {
                    ambiguous = true
                }
                _ => {}
            }
        }
    }
    if ambiguous {
        None
    } else {
        best.map(|(agent, _)| agent)
    }
}

/// An agent identity bound to one immutable registry snapshot.
#[derive(Clone)]
pub struct DeclaredAgent {
    registry: std::sync::Arc<super::PluginRegistry>,
    plugin_index: usize,
    entry_index: usize,
}

impl DeclaredAgent {
    /// Whether `plugin` provides this agent and declares `session_id` for it.
    pub(crate) fn owns_capture(&self, plugin: &str) -> bool {
        self.plugin_id() == plugin && self.contribution().session_id.is_some()
    }

    /// Whether the plugin's worker can report on a launch of this agent.
    pub(crate) fn captures_launches(&self) -> bool {
        self.contribution().session_id.is_some() && self.has_capability("session.write")
    }

    /// Whether the declaration mints the conversation id itself on a fresh launch in this context.
    pub(crate) fn preassigns_in(&self, sandboxed: bool) -> bool {
        self.with_definition(|definition| {
            definition
                .session_support
                .and_then(|support| support.capture)
                .is_some_and(|capture| capture.preassigns_in(sandboxed))
        })
        .unwrap_or(false)
    }

    fn api_version(&self) -> u32 {
        self.registry.all()[self.plugin_index].manifest.api_version
    }

    pub fn contribution(&self) -> &aoe_plugin_api::agent_integration::AgentIntegrationContribution {
        &self.registry.all()[self.plugin_index]
            .manifest
            .agent_integrations[self.entry_index]
    }

    /// Whether the provider reports its own status, which needs the
    /// `session.integration` capability.
    pub(crate) fn reports_status(&self) -> bool {
        self.registry.all()[self.plugin_index]
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability.as_str() == "session.integration")
    }

    /// Whether the plugin's extension publishes the conversation id into the
    /// session's hook sidecar from a sandbox.
    ///
    /// `ExtensionSidecar` reads the sidecar in every context, `Unsupported`
    /// included, so the sandbox context has to be checked here: a host-only
    /// declaration writes nothing into a container.
    pub(crate) fn publishes_sandbox_sidecar(&self) -> bool {
        self.with_definition(|definition| definition.publishes_sandbox_sidecar())
            .unwrap_or(false)
    }

    /// Whether this declaration's provider writes into the session's hook
    /// directory: it reports provider status, installs hook publishers, or
    /// publishes the conversation id from a sandbox. A launch-only declaration
    /// does none of these.
    pub(crate) fn writes_session_hook_dir(&self) -> bool {
        self.with_definition(|definition| definition.mounts_hook_dir)
            .unwrap_or(false)
    }

    pub fn same_identity(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.registry, &other.registry)
            && self.plugin_index == other.plugin_index
            && self.entry_index == other.entry_index
    }

    pub fn while_current<R>(&self, operation: impl FnOnce() -> R) -> Option<R> {
        let registry = super::REGISTRY
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let current = registry.as_ref()?;
        if !std::sync::Arc::ptr_eq(&self.registry, current)
            || !self.registry.all()[self.plugin_index].active()
        {
            return None;
        }
        Some(operation())
    }

    pub fn with_definition<R>(
        &self,
        use_agent: impl FnOnce(&crate::agents::AgentDef) -> R,
    ) -> Option<R> {
        let entry = self.contribution();
        if self.is_host_terminal_takeover() {
            return crate::agents::native_definition(&entry.tool).map(use_agent);
        }
        let data = super::agent_definition::DefinitionData::new(entry);
        let status = self.reports_status();
        let mut definition = data.definition(entry, status)?;
        definition.mounts_hook_dir =
            status || entry.hooks.is_some() || definition.publishes_sandbox_sidecar();
        // A takeover that declares no fork keeps the fallback's whole fork. The argv
        // grammar and the store, which every route reads by native identity, always
        // stay the fallback's.
        let fallback = super::bundled_agents::definition(&entry.tool);
        let mut kept_fork_flags = Vec::new();
        if let Some(fallback) = fallback {
            if entry
                .launch
                .as_ref()
                .is_none_or(|launch| launch.fork.is_none())
            {
                definition.fork_strategy = fallback.fork_strategy;
                definition.fork_host_only = fallback.fork_host_only;
                if definition.legacy_help_flag.is_none() {
                    definition.legacy_help_flag = fallback.legacy_help_flag;
                }
                kept_fork_flags = fork_flags(fallback.fork_strategy);
            }
            definition.native_store = fallback.native_store;
            definition.argv_grammar = fallback.argv_grammar();
        } else {
            definition.native_store = None;
        }
        definition.spans_agent_generations = matches!(
            definition.yolo,
            Some(crate::agents::YoloMode::EitherGeneration { .. })
        ) || matches!(
            definition.fork_strategy,
            crate::agents::ForkStrategy::EitherGeneration { .. }
        ) || fallback
            .is_some_and(|fallback| fallback.spans_agent_generations);
        // An undeclared table stays the bundled one, else the generic one. A declared table
        // replaces the switches, value options and refused subcommands; the bundled selector
        // and hook-disabling rules describe the binary, so declared ones only add to them.
        let grammar = definition.argv_grammar();
        let argv_source = fallback
            .filter(|agent| agent.argv_grammar() == grammar)
            .or_else(|| bundled_agent_for(grammar));
        let bundled = argv_source.and_then(|agent| agent.managed_argv);
        let table = definition
            .managed_argv
            .or(bundled)
            .unwrap_or(crate::agents::GENERIC_MANAGED_ARGV);
        // The resume and fork flags this takeover launches with, declared or kept from the
        // fallback, pick a conversation too, whichever table applies. An inherited table
        // otherwise stays as it is.
        let floor = match definition.managed_argv {
            Some(_) => argv_source.map_or_else(Vec::new, |agent| selector_floor(agent)),
            None => Vec::new(),
        };
        let floor = union(&floor, &kept_fork_flags);
        let floor = union(
            &floor,
            &entry.launch.as_ref().map_or_else(Vec::new, launch_flags),
        );
        let merged = MergedArgv::new(
            table,
            bundled.unwrap_or(crate::agents::ManagedArgv::EMPTY),
            &floor,
        );
        let effective_argv = merged.table(&table);
        definition.managed_argv = Some(effective_argv);
        // A declared startup-turn table replaces the bundled one. Without one, a launch
        // that uses OMP's argv grammar keeps the bundled OMP tables. Either way, the
        // effective managed-argv arities are merged in so validation and stripping read
        // options such as `-m` the same way.
        let declared_turns = entry
            .launch
            .as_ref()
            .and_then(|launch| launch.startup_turns.as_ref());
        let base_turns = match declared_turns {
            Some(_) => definition.startup_turns,
            None if grammar == Some(crate::agents::SessionCaptureBackend::Omp) => {
                argv_source.and_then(|agent| agent.startup_turns)
            }
            _ => None,
        };
        let merged_turns = base_turns.map(|base| MergedStartupTurns::merged(base, effective_argv));
        if let Some(turns) = &merged_turns {
            definition.startup_turns = Some(turns.table());
        }
        Some(use_agent(&definition))
    }

    fn is_host_terminal_takeover(&self) -> bool {
        claims_host_terminal(self.plugin_id(), self.contribution())
    }

    pub(crate) fn dispatch_with_host_terminal_grant<T>(
        &self,
        dispatch: impl FnOnce(bool) -> T,
    ) -> T {
        if !self.is_host_terminal_takeover() {
            return dispatch(true);
        }
        let prepared = &self.registry.all()[self.plugin_index];
        let current = super::REGISTRY.read_safe();
        let approved = current.as_ref().is_some_and(|registry| {
            registry.active().any(|plugin| {
                plugin.id() == prepared.id() && plugin.manifest_hash == prepared.manifest_hash
            })
        });
        // Both routes now run the same native command. Only ownership changes before spawn.
        let result = dispatch(approved);
        drop(current);
        result
    }

    pub fn plugin_id(&self) -> &str {
        self.registry.all()[self.plugin_index].id()
    }

    pub(crate) fn has_capability(&self, capability: &str) -> bool {
        self.registry.all()[self.plugin_index]
            .manifest
            .capabilities
            .iter()
            .any(|c| c.as_str() == capability)
    }
}

fn bundled_agent_for(
    grammar: Option<crate::agents::SessionCaptureBackend>,
) -> Option<&'static crate::agents::AgentDef<'static>> {
    super::bundled_agents::definitions()
        .find(|bundled| grammar.is_some() && bundled.argv_grammar() == grammar)
}

/// Native conversation selectors a declaration cannot turn into ordinary options.
fn selector_floor<'a>(agent: &crate::agents::AgentDef<'a>) -> Vec<&'a str> {
    let mut floor = agent
        .managed_argv
        .map_or_else(Vec::new, |argv| argv.selector_flags.to_vec());
    match agent.session_support.as_ref().map(|support| support.resume) {
        Some(crate::agents::ResumeStrategy::Flag(flag)) => floor.push(flag),
        Some(crate::agents::ResumeStrategy::FlagPair {
            existing,
            new_session,
        }) => floor.extend([existing, new_session]),
        _ => {}
    }
    floor.extend(fork_flags(agent.fork_strategy));
    if agent.argv_grammar() == Some(crate::agents::SessionCaptureBackend::Omp) {
        floor.extend(crate::session::capture::OMP_RESUME_STYLE_FLAGS);
    }
    floor
}

/// The options a fork template or flag passes, across both generation arms.
fn fork_flags<'a>(strategy: crate::agents::ForkStrategy<'a>) -> Vec<&'a str> {
    match strategy {
        crate::agents::ForkStrategy::Template(args) => template_options(args),
        crate::agents::ForkStrategy::Flag(flag) => vec![flag],
        crate::agents::ForkStrategy::EitherGeneration { legacy, current } => {
            let mut flags = fork_flags(*legacy);
            flags.extend(fork_flags(*current));
            flags
        }
        _ => Vec::new(),
    }
}

fn template_options(args: &str) -> Vec<&str> {
    args.split(' ')
        .filter(|word| word.starts_with('-'))
        .collect()
}

/// The options a declared `resume` and `fork` pick a conversation with.
fn launch_flags(launch: &aoe_plugin_api::agent_integration::AgentLaunchDeclaration) -> Vec<&str> {
    let mut flags = match &launch.resume {
        Some(AgentResumeDeclaration::Flag { flag }) => vec![flag.as_str()],
        Some(AgentResumeDeclaration::FlagPair {
            existing,
            new_session,
        }) => vec![existing.as_str(), new_session.as_str()],
        _ => Vec::new(),
    };
    if let Some(fork) = &launch.fork {
        flags.extend(template_options(&fork.args));
    }
    flags
}

/// A declared `managed_argv` joined with the bundled table's selector and hook-disabling
/// rules. A bundled selector is never a switch or value option, so a launch that picks
/// its own conversation stays unmanaged.
struct MergedArgv<'a> {
    value_options: Vec<&'a str>,
    switches: Vec<&'a str>,
    selector_flags: Vec<&'a str>,
    hook_disabling: Vec<&'a str>,
    hook_disabling_unless: Vec<(&'a str, &'a str)>,
}

fn union<'a, T: PartialEq + Copy>(first: &'a [T], second: &'a [T]) -> Vec<T> {
    let mut out = first.to_vec();
    for item in second {
        if !out.contains(item) {
            out.push(*item);
        }
    }
    out
}

impl<'a> MergedArgv<'a> {
    fn new(
        declared: crate::agents::ManagedArgv<'a>,
        bundled: crate::agents::ManagedArgv<'a>,
        floor: &'a [&'a str],
    ) -> Self {
        let selector_flags = union(floor, declared.selector_flags);
        let unselected = |list: &[&'a str]| {
            list.iter()
                .copied()
                .filter(|flag| !selector_flags.contains(flag))
                .collect()
        };
        Self {
            value_options: unselected(declared.value_options),
            switches: unselected(declared.switches),
            hook_disabling: union(bundled.hook_disabling, declared.hook_disabling),
            hook_disabling_unless: union(
                bundled.hook_disabling_unless,
                declared.hook_disabling_unless,
            ),
            selector_flags,
        }
    }

    fn table<'b>(
        &'b self,
        base: &crate::agents::ManagedArgv<'b>,
    ) -> crate::agents::ManagedArgv<'b> {
        crate::agents::ManagedArgv {
            value_options: &self.value_options,
            switches: &self.switches,
            forbidden_subcommands: base.forbidden_subcommands,
            selector_flags: &self.selector_flags,
            hook_disabling: &self.hook_disabling,
            hook_disabling_unless: &self.hook_disabling_unless,
        }
    }
}

/// An inherited startup-turn table with the takeover's managed-argv arities merged in.
struct MergedStartupTurns<'a> {
    value_options: Vec<&'a str>,
    optional_value_options: Vec<&'a str>,
    switches: Vec<&'a str>,
}

impl<'a> MergedStartupTurns<'a> {
    fn merged(
        base: crate::agents::StartupTurns<'a>,
        managed: crate::agents::ManagedArgv<'a>,
    ) -> Self {
        let mut value_options: Vec<&'a str> = base.value_options.to_vec();
        let mut optional_value_options: Vec<&'a str> = base.optional_value_options.to_vec();
        let mut switches: Vec<&'a str> = base.switches.to_vec();
        let push_unique = |list: &mut Vec<&'a str>, flag: &'a str| {
            if !list.contains(&flag) {
                list.push(flag);
            }
        };
        for flag in managed.value_options.iter().copied() {
            switches.retain(|listed| *listed != flag);
            optional_value_options.retain(|listed| *listed != flag);
            push_unique(&mut value_options, flag);
        }
        for flag in managed.switches.iter().copied() {
            value_options.retain(|listed| *listed != flag);
            optional_value_options.retain(|listed| *listed != flag);
            push_unique(&mut switches, flag);
        }
        Self {
            value_options,
            optional_value_options,
            switches,
        }
    }

    fn table(&self) -> crate::agents::StartupTurns<'_> {
        crate::agents::StartupTurns {
            value_options: &self.value_options,
            optional_value_options: &self.optional_value_options,
            switches: &self.switches,
        }
    }
}

/// Whether any active plugin declares a launch command for `tool`.
///
/// Cheap enough to rule out a declaration before resolving config for it.
pub(crate) fn registry_declares(registry: &super::PluginRegistry, tool: &str) -> bool {
    registry.active().any(|plugin| {
        plugin.manifest.agent_integrations.iter().any(|entry| {
            entry.tool == tool
                && entry.command.is_some()
                && launch_declaration_applies(plugin, entry)
        })
    })
}

/// The plugin that provides `instance`'s agent for a pane transcript, when one does.
///
/// A `custom_agents` entry launches another program and owns nothing, while an
/// `agent_command_override` or a stored command override wraps the plugin's own program,
/// so it keeps plugin ownership.
pub fn transcript_provider(instance: &Instance) -> Option<DeclaredAgent> {
    if instance.is_structured()
        || custom_ownership(instance, &instance.tool) != CustomOwnership::Plugin
    {
        return None;
    }
    declared_agent(super::registry(), &instance.tool, std::iter::empty())
}

/// Whether `plugin` may report a captured session id for `instance`.
///
/// Ownership resolves through `declared_agent`, so builtin names, custom
/// wrappers, command overrides and ambiguous declarations grant nothing: only
/// the plugin that provides the row's tool, and declares `session_id` for it,
/// can attribute an id to that row.
pub(crate) fn owns_capture(instance: &Instance, plugin: &str) -> bool {
    instance
        .declared_agent()
        .is_some_and(|agent| agent.owns_capture(plugin))
}

/// Whether `tool` can be launched, or only a featured plugin that is not installed provides it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAvailability {
    Available,
    Unavailable { plugin_id: String, source: String },
}

impl AgentAvailability {
    /// The command that installs the missing plugin.
    pub fn install_hint(&self) -> Option<String> {
        match self {
            Self::Available => None,
            Self::Unavailable { source, .. } => Some(format!("aoe plugin install {source}")),
        }
    }
}

/// `Unavailable` only when no native agent or bundled fallback has `tool`, no installed
/// plugin declares it (a disabled or unapproved one is held, not missing), the featured
/// index names a provider, and that provider plugin is not installed, loaded or skipped at
/// load. Callers rule out a configured custom agent first.
pub fn agent_availability(
    registry: &super::PluginRegistry,
    featured: &super::featured::FeaturedIndex,
    tool: &str,
) -> AgentAvailability {
    if crate::agents::native_definition(tool).is_some() {
        return AgentAvailability::Available;
    }
    let declared = registry.all().iter().any(|plugin| {
        plugin
            .manifest
            .agent_integrations
            .iter()
            .any(|entry| entry.tool == tool)
    });
    match featured.provider_of_agent(tool) {
        Some((plugin_id, entry))
            if !declared && registry.get(plugin_id).is_none() && !installed_on_disk(plugin_id) =>
        {
            AgentAvailability::Unavailable {
                plugin_id: plugin_id.to_owned(),
                source: entry.source.clone(),
            }
        }
        _ => AgentAvailability::Available,
    }
}

/// Why an installed plugin that declares `tool` does not offer it: it is
/// disabled, or awaits approval of its capabilities.
pub fn inactive_provider_message(registry: &super::PluginRegistry, tool: &str) -> Option<String> {
    registry.all().iter().find_map(|plugin| {
        if !plugin
            .manifest
            .agent_integrations
            .iter()
            .any(|entry| entry.tool == tool)
        {
            return None;
        }
        let id = plugin.id();
        if !plugin.enabled {
            Some(format!(
                "Agent '{tool}' comes from plugin {id}, which is disabled. \
                 Enable it with: aoe plugin enable {id}"
            ))
        } else if plugin.needs_reapproval() {
            Some(format!(
                "Agent '{tool}' comes from plugin {id}, which awaits approval. \
                 Approve it with: aoe plugin update {id}"
            ))
        } else {
            None
        }
    })
}

/// A plugin directory the loader may have skipped (host_compat, reserved namespace, id collision).
fn installed_on_disk(plugin_id: &str) -> bool {
    super::plugins_dir().is_ok_and(|dir| dir.join(plugin_id).join("aoe-plugin.toml").is_file())
}

pub fn declared_agent<'a>(
    registry: std::sync::Arc<super::PluginRegistry>,
    tool: &str,
    custom_names: impl IntoIterator<Item = &'a str>,
) -> Option<DeclaredAgent> {
    if custom_names.into_iter().any(|name| name == tool) {
        return None;
    }
    if let Some(builtin) = reserved_builtin(tool) {
        for plugin in registry.active().filter(|plugin| {
            plugin
                .manifest
                .agent_integrations
                .iter()
                .any(|entry| entry.tool == tool && entry.command.is_some())
        }) {
            warn_reserved(plugin.id(), tool, builtin, NAME_COLLISION);
        }
        return None;
    }
    let mut selected = None;
    for (plugin_index, plugin) in registry.all().iter().enumerate() {
        if !plugin.active() {
            continue;
        }
        for (entry_index, entry) in plugin.manifest.agent_integrations.iter().enumerate() {
            if entry.tool == tool
                && entry.command.is_some()
                && launch_declaration_applies(plugin, entry)
            {
                if selected.is_some() {
                    return None;
                }
                selected = Some((plugin_index, entry_index));
            }
        }
    }
    let (plugin_index, entry_index) = selected?;
    Some(DeclaredAgent {
        registry,
        plugin_index,
        entry_index,
    })
}

fn claims_host_terminal(plugin_id: &str, entry: &AgentIntegrationContribution) -> bool {
    super::bundled_agents::host_terminal_provider(&entry.tool) == Some(plugin_id)
        && crate::agents::native_definition(&entry.tool)
            .is_some_and(|agent| entry.command.as_deref() == Some(agent.binary))
        && entry
            .launch
            .as_ref()
            .is_some_and(|launch| *launch == Default::default())
        && !entry.replies
        && entry.provider_versions.is_empty()
        && entry.detection.is_none()
        && entry.reply_fallback.is_none()
        && entry.session_id.is_none()
        && entry.hooks.is_none()
        && entry.trust.is_none()
        && entry.profile.is_none()
        && entry.acp.is_none()
        && entry.extension.is_none()
        && entry.sandbox_mounts.is_empty()
        && entry.store.is_none()
}

/// Select an approved first-wave takeover without admitting it to ACP, sandbox, or resume.
pub(crate) fn host_terminal_takeover(
    registry: std::sync::Arc<super::PluginRegistry>,
    tool: &str,
) -> Option<DeclaredAgent> {
    let provider = super::bundled_agents::host_terminal_provider(tool)?;
    let (plugin_index, plugin) = registry
        .all()
        .iter()
        .enumerate()
        .find(|(_, plugin)| plugin.id() == provider && plugin.active())?;
    let entry_index = plugin
        .manifest
        .agent_integrations
        .iter()
        .position(|entry| entry.tool == tool && claims_host_terminal(plugin.id(), entry))?;
    Some(DeclaredAgent {
        registry,
        plugin_index,
        entry_index,
    })
}

/// The launch command and ready markers the declaration owning `tool` provides,
/// or `None` when no active plugin declares the name or a configured custom
/// agent claims it. Empty markers mean the input box cannot be told from a
/// dialog.
pub fn declared_launch<'a>(
    tool: &str,
    custom_names: impl IntoIterator<Item = &'a str>,
) -> Option<(String, Vec<String>)> {
    let agent = declared_agent(super::registry(), tool, custom_names)?;
    let command = agent.contribution().command.clone()?;
    let markers = agent.with_definition(|definition| {
        definition
            .ready_markers
            .iter()
            .map(|marker| marker.to_string())
            .collect()
    })?;
    Some((command, markers))
}

/// Whether a character could spoof or rewrite displayed text: control
/// characters (Cc) and Unicode format characters (Cf), especially the bidi
/// controls a browser or terminal would otherwise reorder.
fn display_dangerous(c: char) -> bool {
    c.is_control()
        || unicode_general_category::get_general_category(c)
            == unicode_general_category::GeneralCategory::Format
}

/// Display form of a plugin-declared command: control and format characters
/// (terminal escape sequences, which a malicious manifest could otherwise use
/// to rewrite the approval prompt, and bidi characters that would reorder it)
/// become visible `\x..` escapes. The runnable command is never altered, only
/// this disclosure string.
pub fn display_command(command: &str) -> String {
    if !command.chars().any(display_dangerous) {
        return command.to_string();
    }
    let mut out = String::with_capacity(command.len());
    for character in command.chars() {
        if display_dangerous(character) {
            out.extend(character.escape_default());
        } else {
            out.push(character);
        }
    }
    out
}

/// [`display_command`] of one argv element, single-quoted unless it is plain ASCII, so
/// `["a b"]` and `["a", "b"]` disclose differently.
pub(super) fn display_arg(arg: &str) -> String {
    let shown = display_command(arg);
    if !shown.is_empty()
        && shown
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@+,%".contains(&b))
    {
        return shown;
    }
    format!("'{}'", shown.replace('\'', "'\\''"))
}

/// Whether `integration` of `plugin_id` replaces the bundled support for its tool.
pub(crate) fn takes_over(plugin_id: &str, integration: &AgentIntegrationContribution) -> bool {
    (claims_bundled(integration) || claims_bundled_acp(integration))
        && aoe_plugin_api::PluginId::new(plugin_id).is_ok_and(|id| id.is_reserved_namespace())
}

fn claims_bundled_acp(entry: &AgentIntegrationContribution) -> bool {
    super::bundled_agents::contains(&entry.tool)
        && entry.acp.as_ref().is_some_and(|acp| acp.id == entry.tool)
}

#[derive(Ord, PartialOrd, Eq, PartialEq, serde::Serialize)]
enum TakeoverEffect {
    Terminal { sandbox_mounts: bool },
    Acp,
    HostTerminal,
}

pub(super) struct TakeoverPolicy<'a> {
    effects: Option<Vec<(&'a str, TakeoverEffect)>>,
    removed_host_terminal: Option<&'a str>,
}

impl<'a> TakeoverPolicy<'a> {
    pub(super) fn for_manifest(manifest: &'a aoe_plugin_api::PluginManifest) -> Self {
        let mut policy = Self {
            effects: None,
            removed_host_terminal: None,
        };
        if !manifest.id.is_reserved_namespace() {
            return policy;
        }
        for entry in &manifest.agent_integrations {
            let terminal =
                manifest.api_version >= 21 && entry.command.is_some() && entry.launch.is_some();
            if !terminal && entry.acp.is_none() {
                continue;
            }
            // An empty policy records that none of the declarations took over.
            let effects = policy.effects.get_or_insert_with(Vec::new);
            if terminal && claims_host_terminal(manifest.id.as_str(), entry) {
                effects.push((entry.tool.as_str(), TakeoverEffect::HostTerminal));
            } else if terminal
                && super::bundled_agents::host_terminal_provider(&entry.tool)
                    == Some(manifest.id.as_str())
                && entry
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.capture.is_none())
                && entry.store.is_none()
            {
                policy.removed_host_terminal = Some(&entry.tool);
            }
            if !matches_bundled_store(entry) {
                continue;
            }
            if terminal && claims_bundled(entry) {
                effects.push((
                    entry.tool.as_str(),
                    TakeoverEffect::Terminal {
                        sandbox_mounts:
                            crate::session::config::container_config::sandbox_mounts_apply(entry),
                    },
                ));
            }
            if claims_bundled_acp(entry) {
                effects.push((entry.tool.as_str(), TakeoverEffect::Acp));
            }
        }
        policy
    }

    pub(super) fn digest(self) -> Option<String> {
        self.effects
            .map(|mut effects| Self::digest_effects(&mut effects))
    }

    fn digest_effects(effects: &mut [(&str, TakeoverEffect)]) -> String {
        effects.sort_unstable();
        let bytes = serde_json::to_vec(&effects).expect("takeover policy serializes");
        aoe_plugin_api::PluginManifest::hash_bytes(&bytes)
    }

    pub(super) fn covered_by(self, approved: Option<&str>) -> bool {
        if let Some(approved) = approved {
            return self.effects.is_some_and(|mut effects| {
                if Self::digest_effects(&mut effects) == approved {
                    return true;
                }
                let Some(tool) = self.removed_host_terminal else {
                    return false;
                };
                // On an unchanged manifest, removing only the old launch effect cannot
                // widen the grant or pause its other approved behavior.
                effects.push((tool, TakeoverEffect::HostTerminal));
                Self::digest_effects(&mut effects) == approved
            });
        }
        // Before grants recorded this policy, Claude and OMP could take over,
        // but only Claude could replace sandbox mounts.
        self.effects.into_iter().flatten().all(|effect| {
            matches!(
                effect,
                ("claude", _)
                    | (
                        "omp",
                        TakeoverEffect::Acp
                            | TakeoverEffect::Terminal {
                                sandbox_mounts: false
                            }
                    )
            )
        })
    }
}

#[cfg(any(test, debug_assertions))]
pub(crate) fn fixture_takeover_policy(manifest: &aoe_plugin_api::PluginManifest) -> Option<String> {
    TakeoverPolicy::for_manifest(manifest).digest()
}

/// Whether a launch applies `integration`'s `sandbox_mounts`, which is what
/// consent may list as copied. Mirrors `launch_declaration_applies`: a
/// reserved-namespace launch declaration (manifest validation gives it API 21),
/// not an ACP-only takeover.
pub(crate) fn applies_sandbox_mounts(
    plugin_id: &str,
    integration: &AgentIntegrationContribution,
) -> bool {
    claims_bundled(integration)
        && takes_over(plugin_id, integration)
        && matches_bundled_store(integration)
        && crate::session::config::container_config::sandbox_mounts_apply(integration)
}

/// Whether a launch honours `integration`'s provider `forward` and `mounts`, which
/// pull host secrets into a sandbox: only for a reserved-namespace launch takeover.
pub(crate) fn applies_provider_secrets(
    plugin_id: &str,
    integration: &AgentIntegrationContribution,
) -> bool {
    claims_bundled(integration) && takes_over(plugin_id, integration)
}

/// The providers a session of `tool` routes through: the active declaration's
/// `applied_providers`, else the bundled fallback's.
pub fn agent_providers(tool: &str) -> Vec<AgentProvider> {
    registry_agent_providers(super::registry(), tool, std::iter::empty())
}

fn registry_agent_providers<'a>(
    registry: std::sync::Arc<super::PluginRegistry>,
    tool: &str,
    custom_names: impl IntoIterator<Item = &'a str>,
) -> Vec<AgentProvider> {
    match declared_agent(registry, tool, custom_names) {
        Some(agent) => {
            applied_providers(agent.plugin_id(), agent.api_version(), agent.contribution())
        }
        None => super::bundled_agents::providers(tool).to_vec(),
    }
}

/// The providers `integration` routes its tool through once active, which is
/// what consent lists: its own, without `forward` and `mounts` unless they
/// apply; the bundled fallback's for a takeover that omits them or has no
/// launch to replace them with; none when the entry can never be active.
pub(crate) fn applied_providers(
    plugin_id: &str,
    api_version: u32,
    integration: &AgentIntegrationContribution,
) -> Vec<AgentProvider> {
    if api_version < 76 {
        return Vec::new();
    }
    let tool = &integration.tool;
    if super::bundled_agents::contains(tool) {
        return if inherits_bundled_providers(plugin_id, api_version, integration) {
            super::bundled_agents::providers(tool).to_vec()
        } else if takes_over(plugin_id, integration) {
            integration.providers.clone()
        } else {
            Vec::new()
        };
    }
    if reserved_builtin(tool).is_some() {
        return Vec::new();
    }
    integration
        .providers
        .iter()
        .map(|provider| AgentProvider {
            forward: Vec::new(),
            mounts: Vec::new(),
            ..provider.clone()
        })
        .collect()
}

/// Whether `integration` takes over a bundled tool and keeps the fallback's providers.
fn inherits_bundled_providers(
    plugin_id: &str,
    api_version: u32,
    integration: &AgentIntegrationContribution,
) -> bool {
    api_version >= 76
        && super::bundled_agents::contains(&integration.tool)
        && takes_over(plugin_id, integration)
        && (integration.providers.is_empty() || !applies_provider_secrets(plugin_id, integration))
}

/// [`agent_providers`] for an ACP agent: those of the tool paired with the registry row
/// its launch runs, an `agent_detect_as` base's included, even when empty. Without a row,
/// the tool of core's native agent or of the agent's name; `None` when that has none or
/// the user's own command runs, so the caller may inherit; empty when that command cannot
/// launch. A custom agent in `session` shadows a plugin tool of its name.
fn registry_acp_agent_providers(
    registry: std::sync::Arc<super::PluginRegistry>,
    agent: &str,
    session: &crate::session::config::SessionConfig,
) -> Option<Vec<AgentProvider>> {
    let rows = crate::acp::AgentRegistry::with_snapshot(&registry);
    let row = rows.launched_row(agent, session);
    if row.is_none() {
        if let Some(command) = crate::acp::agent_registry::acp_cmd_override(session, agent) {
            // A command the launch cannot run offers no choices.
            return crate::acp::AgentSpec::from_acp_cmd(agent, command)
                .is_err()
                .then(Vec::new);
        }
    }
    // An approved ACP-only takeover must not gain the paired tool's provider
    // grants merely by upgrading the host past the released API ceiling.
    if let Some(crate::acp::resolved_agent::AcpAgentSource::Plugin { plugin_id }) =
        row.map(|row| &row.source)
    {
        if registry
            .get(plugin_id)
            .is_some_and(|plugin| plugin.manifest.api_version < 76)
        {
            return Some(Vec::new());
        }
    }
    let tool = match row {
        Some(row) => row.paired_tool.as_deref().unwrap_or(agent),
        None => crate::acp::agent_profiles::resolve(agent)
            .native_config_agent
            .unwrap_or(agent),
    };
    let providers = config_identity_providers(registry, tool, None, session);
    (row.is_some() || !providers.is_empty()).then_some(providers)
}

/// The custom agents in `session` that shadow a plugin tool of their name.
fn custom_agent_names(
    session: &crate::session::config::SessionConfig,
) -> impl Iterator<Item = &str> {
    session
        .custom_agents
        .iter()
        .filter(|(_, command)| !command.trim().is_empty())
        .map(|(name, _)| name.as_str())
}

/// The providers a session of `agent` run with `command` routes through: its own, else
/// those of the native agent a custom agent or wrapper resolves to. An ACP lookup
/// (`command` is `None`) keeps the list of the row its launch runs, empty or not; a
/// terminal lookup reads the tool `agent` itself, since its launch runs `command` and no
/// ACP row. A plugin agent never inherits, whatever command its session stores.
pub fn session_agent_providers(
    agent: &str,
    command: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Vec<AgentProvider> {
    let registry = super::registry();
    if command.is_none() {
        if let Some(providers) = registry_acp_agent_providers(registry.clone(), agent, session) {
            return providers;
        }
    }
    config_identity_providers(registry, agent, command, session)
}

/// Config mounts and provider inheritance use the same ownership decision. ACP
/// callers first select their actual registry row, then pass its paired tool here.
fn config_identity_providers(
    registry: std::sync::Arc<super::PluginRegistry>,
    tool: &str,
    command: Option<&str>,
    session: &crate::session::config::SessionConfig,
) -> Vec<AgentProvider> {
    use crate::session::config::container_config::{
        sandbox_config_identity_in, SandboxConfigIdentity,
    };
    match sandbox_config_identity_in(registry.clone(), tool, command, session) {
        SandboxConfigIdentity::Declared(agent) => {
            applied_providers(agent.plugin_id(), agent.api_version(), agent.contribution())
        }
        SandboxConfigIdentity::Native(native) => {
            // A custom command of the native tool's own name also shadows its
            // declaration; it retains the bundled config/providers, not plugin grants.
            let shadows = custom_agent_names(session).chain(
                session
                    .agent_command_override
                    .iter()
                    .filter(|(_, command)| !command.trim().is_empty())
                    .map(|(name, _)| name.as_str()),
            );
            registry_agent_providers(registry, native.name, shadows)
        }
        SandboxConfigIdentity::Unresolved => Vec::new(),
    }
}

/// [`session_agent_providers`] from `session`, each forwarding and mounting only what the
/// same provider of `grant` does under `profile`, nothing without one: a repository's settings
/// route a session but never pull host variables or files into its sandbox. Every plan of a
/// launch (container, exec environment, ACP spawn) reads its providers from here.
pub fn launch_agent_providers(
    agent: &str,
    command: Option<&str>,
    session: &crate::session::config::SessionConfig,
    grant: Option<&str>,
    profile: &crate::session::config::SessionConfig,
) -> Vec<AgentProvider> {
    let granted = grant.map_or_else(Vec::new, |grant| {
        session_agent_providers(grant, command, profile)
    });
    let mut providers = session_agent_providers(agent, command, session);
    for provider in &mut providers {
        let grant = granted.iter().find(|g| g.id == provider.id);
        provider.forward = grant.map(|g| g.forward.clone()).unwrap_or_default();
        provider.mounts = grant.map(|g| g.mounts.clone()).unwrap_or_default();
    }
    providers
}

/// [`launch_agent_providers`] for an ACP launch of `agent` in a session of `tool`, granted
/// through `crate::acp::agent_registry::granting_acp_agent_name`.
pub fn acp_launch_providers(
    registry: &crate::acp::AgentRegistry,
    agent: &str,
    tool: &str,
    merged: &crate::session::config::Config,
    profile: &crate::session::config::SessionConfig,
) -> Vec<AgentProvider> {
    let grant = crate::acp::agent_registry::granting_acp_agent_name(
        registry,
        &merged.session,
        merged.acp.resolved_default_agent(),
        profile,
        tool,
        agent,
    );
    launch_agent_providers(agent, None, &merged.session, grant.as_deref(), profile)
}

/// The providers a structured create of `tool` can switch between under `config`: those of
/// the ACP agent the create's spawn picks, as its session row and a switch read them. None
/// when no ACP agent serves `tool`.
pub fn structured_agent_providers(
    agents: &crate::acp::AgentRegistry,
    config: &crate::session::Config,
    tool: &str,
) -> Vec<AgentProvider> {
    crate::acp::agent_registry::pick_own_acp_agent_name(agents, &config.session, tool, None)
        .map(|agent| session_agent_providers(&agent, None, &config.session))
        .unwrap_or_default()
}

/// A tool's bundled ACP env and providers an inheriting takeover keeps.
pub(super) type Inherited = (String, Option<AcpEnv>, Vec<AgentProvider>);

/// Digest of the bundled env and providers every inheriting takeover in
/// `integrations` keeps, so a grant is bound to them. `None` when none inherits.
pub(crate) fn inherited_env_policy(
    plugin_id: &str,
    api_version: u32,
    integrations: &[AgentIntegrationContribution],
) -> Option<String> {
    let inherited: Vec<Inherited> = integrations
        .iter()
        .filter_map(|integration| {
            let tool = &integration.tool;
            let env = integration
                .acp
                .as_ref()
                .is_some_and(|acp| acp.env == AcpEnv::default())
                .then(|| crate::acp::AgentRegistry::builtin_env_for(tool))
                .flatten()
                .filter(|_| takes_over(plugin_id, integration));
            let providers = if inherits_bundled_providers(plugin_id, api_version, integration) {
                super::bundled_agents::providers(tool).to_vec()
            } else {
                Vec::new()
            };
            (env.is_some() || !providers.is_empty()).then(|| (tool.clone(), env, providers))
        })
        .collect();
    inherited_env_digest(api_version, inherited)
}

/// Digest of each declared ACP adapter's install inputs, by ACP agent id.
/// Only reads the files; the install validates the lock. An adapter whose inputs
/// cannot be read is left out, so no grant covers it and it refuses to install.
pub(crate) fn adapter_digests(
    plugin_dir: &std::path::Path,
    integrations: &[AgentIntegrationContribution],
) -> std::collections::BTreeMap<String, String> {
    use crate::acp::adapter_lock::{inputs_digest, read_inputs};
    integrations
        .iter()
        .filter_map(|i| i.acp.as_ref())
        .filter_map(|acp| {
            let inputs = read_inputs(plugin_dir, &acp.adapter.as_ref()?.package_dir).ok()?;
            Some((acp.id.clone(), inputs_digest(&inputs)))
        })
        .collect()
}

/// `sha256:<hex>` over the tool-sorted entries, with each env's lists sorted.
/// Provider order stays: it decides which `active_when` wins.
pub(super) fn inherited_env_digest(
    api_version: u32,
    mut inherited: Vec<Inherited>,
) -> Option<String> {
    if inherited.is_empty() {
        return None;
    }
    inherited.sort_by(|a, b| a.0.cmp(&b.0));
    for env in inherited.iter_mut().filter_map(|entry| entry.1.as_mut()) {
        env.allowlist.sort();
        env.host_only.sort();
    }
    // API 75 approvals serialized only inherited env. Their unchanged grants
    // must keep the released digest while new provider grants remain inactive.
    let bytes = if api_version < 76 {
        let envs: Vec<_> = inherited
            .iter()
            .filter_map(|(tool, env, _)| env.as_ref().map(|env| (tool, env)))
            .collect();
        serde_json::to_vec(&envs).expect("env serializes")
    } else {
        serde_json::to_vec(&inherited).expect("env serializes")
    };
    Some(aoe_plugin_api::PluginManifest::hash_bytes(&bytes))
}

fn quoted_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| quoted(value))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A literal in double quotes, so a value holding `, ` can't read as two.
fn quoted(value: &str) -> String {
    format!(
        "\"{}\"",
        display_command(&value.replace('\\', "\\\\").replace('"', "\\\""))
    )
}

/// Whether `tool` always runs in Yolo mode in `view`. A plugin agent's `launch`
/// declaration decides a terminal launch itself; anything else follows
/// [`crate::acp::runs_always_yolo`].
pub fn runs_always_yolo(
    launch: Option<&aoe_plugin_api::agent_integration::AgentLaunchDeclaration>,
    tool: &str,
    view: crate::session::View,
    agent_acp_cmd: &std::collections::HashMap<String, String>,
    agent_detect_as: &std::collections::HashMap<String, String>,
) -> bool {
    match launch.filter(|_| view == crate::session::View::Terminal) {
        Some(launch) => launch.yolo.as_ref().is_some_and(yolo_always_on),
        None => crate::acp::runs_always_yolo(tool, view, agent_acp_cmd, agent_detect_as),
    }
}

/// As [`runs_always_yolo`], but true when any generation arm is always-on.
/// The automatic-start refusal uses this so an unresolved generation is not started.
pub fn runs_always_yolo_in_any_generation(
    launch: Option<&aoe_plugin_api::agent_integration::AgentLaunchDeclaration>,
    tool: &str,
    view: crate::session::View,
    agent_acp_cmd: &std::collections::HashMap<String, String>,
    agent_detect_as: &std::collections::HashMap<String, String>,
) -> bool {
    match launch.filter(|_| view == crate::session::View::Terminal) {
        Some(launch) => launch.yolo.as_ref().is_some_and(yolo_always_on_any_arm),
        None => crate::acp::runs_always_yolo(tool, view, agent_acp_cmd, agent_detect_as),
    }
}

pub(crate) fn yolo_always_on(yolo: &AgentYoloDeclaration) -> bool {
    match yolo {
        AgentYoloDeclaration::Always => true,
        AgentYoloDeclaration::EitherGeneration {
            legacy, current, ..
        } => yolo_always_on(legacy) && yolo_always_on(current),
        AgentYoloDeclaration::Flag { .. } | AgentYoloDeclaration::Env { .. } => false,
    }
}

fn yolo_always_on_any_arm(yolo: &AgentYoloDeclaration) -> bool {
    match yolo {
        AgentYoloDeclaration::Always => true,
        AgentYoloDeclaration::EitherGeneration {
            legacy, current, ..
        } => yolo_always_on_any_arm(legacy) || yolo_always_on_any_arm(current),
        AgentYoloDeclaration::Flag { .. } | AgentYoloDeclaration::Env { .. } => false,
    }
}

/// The quoted `launch.env` map, or `None` when it is empty. The value is quoted
/// as well as escaped: unquoted, one entry whose value holds `, KEY=` reads as
/// two, and the approval prompt is the only place the user sees what they approve.
pub fn launch_env_line(
    launch: &aoe_plugin_api::agent_integration::AgentLaunchDeclaration,
) -> Option<String> {
    (!launch.env.is_empty()).then(|| {
        format!(
            "  launch environment: {}",
            launch
                .env
                .iter()
                .map(|(key, value)| format!("{}={value:?}", display_command(key)))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// The managed argv tables. Selector flags and hook-disabling options get their own
/// lines: they change which conversation resumes and whether AoE's hooks run.
///
/// `floor` lists the selectors the host keeps whatever is declared. A switch or value option on
/// it is dropped at launch, so it is not listed as admitted.
fn managed_argv_consent_lines(
    argv: &aoe_plugin_api::agent_integration::ManagedArgvDeclaration,
    floor: &[&str],
) -> Vec<String> {
    let join = |list: &[String]| {
        list.iter()
            .map(|value| display_command(value))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let admitted = |list: &[String]| -> Vec<String> {
        list.iter()
            .filter(|flag| !floor.contains(&flag.as_str()))
            .cloned()
            .collect()
    };
    let mut lines = Vec::new();
    for (label, list) in [
        ("managed value options", &admitted(&argv.value_options)),
        ("managed switches", &admitted(&argv.switches)),
        ("managed refused subcommands", &argv.forbidden_subcommands),
        (
            "Session selectors, which pick the conversation instead of AoE",
            &argv.selector_flags,
        ),
    ] {
        if !list.is_empty() {
            lines.push(format!("  {label}: {}", join(list)));
        }
    }
    let disabling: Vec<String> = argv
        .hook_disabling
        .iter()
        .map(|flag| display_command(flag))
        .chain(argv.hook_disabling_unless.iter().map(|rule| {
            format!(
                "{} without {}",
                display_command(&rule.option),
                display_command(&rule.contains)
            )
        }))
        .collect();
    if !disabling.is_empty() {
        lines.push(format!(
            "  Disables AoE session hooks: {}",
            disabling.join(", ")
        ));
    }
    lines
}

fn yolo_description(yolo: &AgentYoloDeclaration) -> String {
    match yolo {
        AgentYoloDeclaration::Flag { flag } => display_command(flag),
        AgentYoloDeclaration::Always => "always".to_string(),
        AgentYoloDeclaration::Env { key, value } => {
            format!("{}={}", display_command(key), display_command(value))
        }
        AgentYoloDeclaration::EitherGeneration {
            legacy, current, ..
        } => {
            format!(
                "{} (old) / {} (new)",
                yolo_description(legacy),
                yolo_description(current)
            )
        }
    }
}

pub fn host_terminal_consent_line(
    plugin_id: &str,
    integration: &AgentIntegrationContribution,
) -> Option<String> {
    if super::bundled_agents::host_terminal_provider(&integration.tool) != Some(plugin_id)
        || integration.launch.is_none()
    {
        return None;
    }
    let tool = display_command(&integration.tool);
    Some(if claims_host_terminal(plugin_id, integration) {
        format!("  Replaces bundled launch for {tool} in new host Terminal sessions and restarts of sessions it owns")
    } else {
        format!("  Does not replace bundled launch for {tool}: requires the native executable and launch-only metadata")
    })
}

/// Display every declaration without interpreting its contents as terminal control sequences.
pub fn consent_lines(
    plugin_id: &str,
    api_version: u32,
    integration: &AgentIntegrationContribution,
) -> Vec<String> {
    let mut lines = vec![format!(
        "{}: {}",
        display_command(&integration.tool),
        integration
            .command
            .as_deref()
            .map(display_command)
            .unwrap_or_else(|| "No launch command declared".to_string())
    )];
    if let Some(name) = &integration.display_name {
        lines.push(format!("  display name: {}", display_command(name)));
    }
    let takes_over = takes_over(plugin_id, integration);
    lines.extend(host_terminal_consent_line(plugin_id, integration));
    if let Some(bundled) =
        super::bundled_agents::definition(&integration.tool).filter(|_| takes_over)
    {
        lines.push(format!(
            "  Replaces bundled {} support",
            display_command(bundled.display_name)
        ));
    }
    if let Some(launch) = &integration.launch {
        let mut flags = Vec::new();
        for (name, flag) in [
            ("oneshot", &launch.oneshot_flag),
            ("instruction", &launch.instruction_flag),
            ("model", &launch.model_flag),
            ("session name", &launch.session_name_flag),
            ("cheap model", &launch.oneshot_cheap_model),
            ("resume command", &launch.resume_command),
        ] {
            if let Some(flag) = flag {
                flags.push(format!("{name} {}", display_command(flag)));
            }
        }
        if launch.oneshot_flag_takes_prompt {
            flags.push("oneshot flag takes the prompt".to_string());
        }
        if let Some(yolo) = &launch.yolo {
            flags.push(format!("yolo {}", yolo_description(yolo)));
        }
        if !flags.is_empty() {
            lines.push(format!("  launch flags: {}", flags.join("; ")));
        }
        if let Some(delay) = launch.send_keys_enter_delay_ms {
            lines.push(format!("  enter delay: {delay} ms"));
        }
        if !launch.ready_markers.is_empty() {
            lines.push(format!(
                "  ready markers: {}",
                launch
                    .ready_markers
                    .iter()
                    .map(|value| display_command(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !launch.blocked_markers.is_empty() {
            lines.push(format!(
                "  blocked markers: {}",
                launch
                    .blocked_markers
                    .iter()
                    .map(|value| display_command(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !launch.aliases.is_empty() {
            lines.push(format!(
                "  aliases: {}",
                launch
                    .aliases
                    .iter()
                    .map(|value| display_command(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !launch.container_env.is_empty() {
            lines.push(format!(
                "  sandbox environment: {}",
                launch
                    .container_env
                    .iter()
                    .map(|(key, value)| format!(
                        "{}={}",
                        display_command(key),
                        display_command(value)
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines.extend(launch_env_line(launch));
        if let Some(fork) = &launch.fork {
            lines.push(format!("  fork: {}", display_command(&fork.args)));
        }
        if let Some(argv) = &launch.managed_argv {
            let grammar = super::bundled_agents::definition(&integration.tool)
                .and_then(|bundled| bundled.argv_grammar())
                .or_else(|| match launch.capture.as_ref()?.backend {
                    aoe_plugin_api::agent_integration::AgentCaptureBackend::Omp => {
                        Some(crate::agents::SessionCaptureBackend::Omp)
                    }
                    aoe_plugin_api::agent_integration::AgentCaptureBackend::ExtensionSidecar => {
                        Some(crate::agents::SessionCaptureBackend::ExtensionSidecar)
                    }
                    _ => None,
                });
            lines.extend(managed_argv_consent_lines(
                argv,
                &bundled_agent_for(grammar).map_or_else(Vec::new, |agent| selector_floor(agent)),
            ));
        }
        if let Some(resume) = &launch.resume {
            let resume = match resume {
                AgentResumeDeclaration::Flag { flag } => format!("flag {}", display_command(flag)),
                AgentResumeDeclaration::FlagPair {
                    existing,
                    new_session,
                } => format!(
                    "flags {} / {}",
                    display_command(existing),
                    display_command(new_session)
                ),
                AgentResumeDeclaration::Subcommand { command } => {
                    format!("subcommand {}", display_command(command))
                }
            };
            lines.push(format!("  resume: {resume}"));
        }
        if let Some(turns) = &launch.startup_turns {
            let join = |list: &[String]| {
                list.iter()
                    .map(|value| display_command(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut tables = Vec::new();
            for (label, list) in [
                ("value options", &turns.value_options),
                ("optional value options", &turns.optional_value_options),
                ("switches", &turns.switches),
            ] {
                if !list.is_empty() {
                    tables.push(format!("{label}: {}", join(list)));
                }
            }
            if tables.is_empty() {
                lines.push("  startup turns: positional words are turns".to_string());
            } else {
                lines.push(format!("  startup turns: {}", tables.join("; ")));
            }
        }
        if let Some(capture) = &launch.capture {
            let deprecated =
                if capture.backend == aoe_plugin_api::agent_integration::AgentCaptureBackend::Omp {
                    " (deprecated)"
                } else {
                    ""
                };
            lines.push(format!(
                "  capture: {:?}{} (host {:?}, sandbox {:?})",
                capture.backend, deprecated, capture.host, capture.sandbox
            ));
        }
        lines.push(format!(
            "  host only: {}",
            if launch.host_only { "yes" } else { "no" }
        ));
        if let Some(hint) = &launch.install_hint {
            lines.push(format!("  install: {}", display_command(hint)));
        }
    }
    if let Some(detection) = &integration.detection {
        lines.push(format!("  detection: {:?}", detection.mode));
        // A rule can pin a status, so the prompt names every rule and not a count.
        for rule in detection.pane.iter().flatten() {
            let matcher = match (&rule.contains, &rule.regex) {
                (Some(contains), None) => {
                    format!("contains {:?}", display_command(contains))
                }
                (None, Some(regex)) => format!("regex {}", display_command(regex)),
                _ => "no matcher".to_string(),
            };
            lines.push(format!(
                "    pane rule: {} when it matches {matcher}",
                format!("{:?}", rule.status).to_lowercase()
            ));
        }
    }
    // A host-only declaration has no sandbox to report from.
    if !integration
        .launch
        .as_ref()
        .is_some_and(|launch| launch.host_only)
    {
        lines.push(format!(
            "  sandbox reports: {}/<session id>",
            crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER
        ));
    }
    if !integration.provider_versions.is_empty() {
        lines.push(format!(
            "  provider versions: {}",
            integration
                .provider_versions
                .iter()
                .map(|value| display_command(value))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines.push(format!(
        "  native replies: {}",
        if integration.replies { "yes" } else { "no" }
    ));
    if let Some(reply) = &integration.reply_fallback {
        let labels = |keys: &[AgentKeyDeclaration]| {
            keys.iter()
                .map(|key| match key {
                    AgentKeyDeclaration::Literal { value } => {
                        format!("literal {:?}", display_command(value))
                    }
                    AgentKeyDeclaration::Named { value } => {
                        format!("key {}", display_command(value))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let always = reply
            .allow_always
            .as_ref()
            .map_or_else(String::new, |keys| {
                format!(", allow always [{}]", labels(keys))
            });
        lines.push(format!(
            "  reply fallback: allow [{}], deny [{}]{always}",
            labels(&reply.allow),
            labels(&reply.deny)
        ));
    }
    if let Some(profile) = &integration.profile {
        lines.extend(profile_consent_lines(profile));
    }
    if let Some(hooks) = &integration.hooks {
        let relocated = hooks.config_dir_env_var.as_ref().and_then(|var| {
            let file = std::path::Path::new(&hooks.settings_rel_path).file_name()?;
            Some(format!(
                " or ${}/{}",
                display_command(var),
                display_command(&file.to_string_lossy())
            ))
        });
        lines.push(format!(
            "  hooks: writes AoE agent hooks into ~/{}{}",
            display_command(&hooks.settings_rel_path),
            relocated.unwrap_or_default()
        ));
        for event in &hooks.events {
            let mut parts = Vec::new();
            if let Some(matcher) = &event.matcher {
                parts.push(format!("matcher {}", display_command(matcher)));
            }
            if let Some(status) = event.status {
                parts.push(format!("writes {status:?}"));
            }
            if let Some(field) = event.identity_field {
                parts.push(format!("publishes {field:?}"));
            }
            if !event.waiting_tools.is_empty() {
                parts.push(format!(
                    "waiting on {}",
                    event
                        .waiting_tools
                        .iter()
                        .map(|tool| display_command(tool))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            lines.push(format!(
                "    {}: {}",
                display_command(&event.event),
                parts.join("; ")
            ));
        }
    }
    if let Some(trust) = &integration.trust {
        let relocated = trust
            .config_dir_env_var
            .as_ref()
            .map(|var| {
                format!(
                    " or ${}/{}",
                    display_command(var),
                    display_command(&trust.file)
                )
            })
            .unwrap_or_default();
        let write = match aoe_plugin_api::agent_integration::parse_trust_pointer(&trust.pointer) {
            Some(aoe_plugin_api::agent_integration::TrustPointer::Append(list)) => format!(
                "appends the project path to /{} in",
                display_command(&list.join("/"))
            ),
            _ => format!(
                "writes {} = {} into",
                display_command(&trust.pointer),
                match &trust.value {
                    AgentTrustValue::Bool(value) => value.to_string(),
                    AgentTrustValue::String(value) => format!("{:?}", display_command(value)),
                }
            ),
        };
        lines.push(format!(
            "  trust: {write} ~/{}{} (sandbox: {:?}); kept on uninstall",
            display_command(&trust.file),
            relocated,
            trust.sandbox
        ));
    }
    let applied_mounts = if applies_sandbox_mounts(plugin_id, integration) {
        &integration.sandbox_mounts[..]
    } else {
        &[]
    };
    for mount in applied_mounts {
        let list = |label: &str, names: &[String]| {
            (!names.is_empty()).then(|| {
                format!(
                    "{label}: {}",
                    names
                        .iter()
                        .map(|name| display_command(name))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
        };
        let home: Vec<String> = mount
            .home_seed_files
            .iter()
            .map(|file| file.name.clone())
            .collect();
        let refreshed: Vec<String> = mount
            .copy_files
            .iter()
            .filter(|name| !mount.preserve_files.contains(name))
            .cloned()
            .collect();
        let parts: Vec<String> = [
            list("refreshed each launch", &refreshed),
            list("seeded when absent", &mount.copy_dirs),
            list("kept once present", &mount.preserve_files),
            list("imports followed in", &mount.follow_imports_in),
            list("home files", &home),
        ]
        .into_iter()
        .flatten()
        .collect();
        let detail = if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join("; "))
        };
        lines.push(format!(
            "  sandbox mount: copies ~/{} into the sandbox at /root/{}{detail}; new stores are also seeded from the bundled {} defaults",
            display_command(&mount.host_dir),
            display_command(&mount.container_dir),
            display_command(&integration.tool)
        ));
    }
    lines.extend(
        applied_providers(plugin_id, api_version, integration)
            .iter()
            .map(provider_consent_line),
    );
    if let Some(acp) = &integration.acp {
        let inherited = takes_over
            .then(|| crate::acp::AgentRegistry::builtin_env_for(&integration.tool))
            .flatten();
        lines.extend(acp_consent_lines(acp, api_version, inherited));
    }
    lines
}

/// The consent line for one provider a declaration applies.
pub fn provider_consent_line(provider: &AgentProvider) -> String {
    let shown = |names: &mut dyn Iterator<Item = &String>| {
        names
            .map(|name| display_command(name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    if !provider.env.is_empty() {
        parts.push(format!(
            "sets {}",
            provider
                .env
                .iter()
                .map(|(key, value)| format!("{}={value:?}", display_command(key)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !provider.forward.is_empty() {
        parts.push(format!(
            "forwards host {} into the sandbox",
            shown(&mut provider.forward.iter())
        ));
    }
    for mount in &provider.mounts {
        let source = [
            mount
                .host_path_env
                .as_ref()
                .map(|var| format!("${}", display_command(var))),
            mount
                .host_path
                .as_ref()
                .map(|path| format!("~/{}", display_command(path))),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", else ");
        parts.push(format!(
            "mounts {source} at /root/{} (read-only; writable on a runtime that cannot enforce read-only, such as Apple Container)",
            display_command(&mount.container_path)
        ));
    }
    let mut line = format!(
        "  provider {} ({})",
        display_command(&provider.id),
        display_command(&provider.label)
    );
    if !parts.is_empty() {
        line.push_str(&format!(": {}", parts.join("; ")));
    }
    line
}

/// `inherited` is the bundled adapter's env a takeover keeps when it declares none.
fn acp_consent_lines(
    acp: &AcpDeclaration,
    api_version: u32,
    inherited: Option<AcpEnv>,
) -> Vec<String> {
    let mut lines = vec![format!(
        "  Provides ACP agent {} ({}) through proxy {}",
        display_command(&acp.id),
        display_command(&acp.display_name),
        display_command(&acp.proxy.command)
    )];
    if let Some(forks) = acp.structured_fork {
        let answer = if forks { "yes" } else { "no" };
        lines.push(format!("  ACP Structured view fork: {answer}"));
    }
    if !acp.aliases.is_empty() {
        lines.push(format!(
            "    ACP aliases: {}",
            acp.aliases
                .iter()
                .map(|alias| display_command(alias))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !acp.adapter_args.is_empty() {
        lines.push(format!(
            "    ACP adapter arguments: {}",
            acp.adapter_args
                .iter()
                .map(|arg| display_arg(arg))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    if let Some(model) = acp
        .provider_switch_model
        .as_ref()
        .filter(|_| api_version >= 76)
    {
        lines.push(format!(
            "    ACP model after a provider switch: {}",
            display_command(model)
        ));
    }
    if let Some(adapter) = &acp.adapter {
        lines.push(format!(
            "    ACP adapter: {}@{}",
            display_command(&adapter.upstream_package),
            display_command(&adapter.upstream_pin)
        ));
        lines.push(format!(
            "    ACP adapter directory: {}; its package.json and package-lock.json are part of this approval",
            display_command(&adapter.package_dir)
        ));
        if let Some(cli) = &adapter.agent_cli {
            lines.push(format!(
                "    ACP agent CLI: {} ({}), passed to the adapter in {}",
                display_command(&cli.binary),
                display_command(cli.display_name.as_deref().unwrap_or(&acp.display_name)),
                display_command(&cli.env)
            ));
        }
        if let Some(binary) = &adapter.binary {
            lines.push(format!(
                "    ACP adapter binaries: {}; digests from {}",
                binary
                    .assets
                    .iter()
                    .map(|(target, asset)| format!(
                        "{} = {}",
                        display_command(target),
                        display_command(asset)
                    ))
                    .collect::<Vec<_>>()
                    .join(", "),
                match binary.digests {
                    AcpDigestSource::Sha256Asset => "sha256 asset",
                    AcpDigestSource::ReleaseApi => "release API",
                }
            ));
        }
    }
    let kept = (acp.env == AcpEnv::default())
        .then_some(inherited)
        .flatten();
    let env = kept.as_ref().unwrap_or(&acp.env);
    let origin = if kept.is_some() {
        " (kept from the bundled adapter)"
    } else {
        ""
    };
    if !env.allowlist.is_empty() {
        let keys = env.allowlist.iter().map(|key| {
            let shown = display_command(key);
            if env.host_only.contains(key) {
                format!("{shown} (host only)")
            } else {
                shown
            }
        });
        lines.push(format!(
            "    ACP env forwarded{origin}: {}",
            keys.collect::<Vec<_>>().join(", ")
        ));
    }
    if !env.defaults.is_empty() {
        lines.push(format!(
            "    ACP env defaults{origin}: {}",
            env.defaults
                .iter()
                .map(|(key, value)| format!("{}={}", display_command(key), display_command(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(compat) = &acp.compat {
        let mut parts = Vec::new();
        if let Some(name) = &compat.expected_agent_name {
            parts.push(format!("name {}", display_command(name)));
        }
        if let Some(min) = &compat.min_version {
            parts.push(format!("min version {}", display_command(min)));
        }
        parts.extend(
            compat.capability_min_versions.iter().map(|(name, min)| {
                format!("{} from {}", display_command(name), display_command(min))
            }),
        );
        lines.push(format!("    ACP compat: {}", parts.join("; ")));
    }
    if !acp.profile.modes.is_empty() {
        lines.push(format!(
            "    ACP modes: {}",
            acp.profile
                .modes
                .iter()
                .map(|mode| format!("{} ({:?})", display_command(&mode.id), mode.approval_class))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(initial) = &acp.profile.initial_mode {
        lines.push(format!(
            "    ACP initial mode: {}",
            display_command(initial)
        ));
    }
    if let Some(shared) = acp.transcript_shared_with_cli {
        lines.push(format!(
            "    ACP conversation resumable in the agent's CLI: {}",
            if shared { "yes" } else { "no" }
        ));
    }
    lines.push(format!(
        "    ACP failure policy: {}",
        match acp.failure_policy {
            AcpFailurePolicy::NeutralBoot => "start on the neutral boot",
            AcpFailurePolicy::Refuse => "refuse the session",
        }
    ));
    lines
}

/// The declared client profile: capability flags and name lists the dashboard and TUI act on,
/// and the memory path regex a browser runs.
fn profile_consent_lines(profile: &AgentProfileDeclaration) -> Vec<String> {
    let flags: Vec<&str> = [
        ("exit plan mode", profile.supports_exit_plan_mode),
        ("wakeup tools", profile.supports_wakeup_tools),
        ("heartbeat keepalives", profile.emits_heartbeat_keepalives),
        ("subagents", profile.supports_subagents),
        ("todos", profile.todos),
        ("skills", profile.skills),
        ("mobile monitor only", profile.mobile_monitor_only),
    ]
    .into_iter()
    .filter_map(|(name, on)| on.then_some(name))
    .collect();
    let cards = &profile.card_aliases;
    let titles = &profile.special_titles;
    let presented: Vec<String> = profile.tool_presentations.keys().cloned().collect();
    let mut lines = vec![format!(
        "  profile: {}",
        if flags.is_empty() {
            "no capabilities".to_string()
        } else {
            flags.join(", ")
        }
    )];
    for (label, values) in [
        ("parent meta namespaces", &profile.parent_meta_namespaces),
        ("subagent tools", &profile.subagent_tool_names),
        ("mcp prefixes", &profile.mcp_prefixes),
        ("execute cards", &cards.execute),
        ("read cards", &cards.read),
        ("edit cards", &cards.edit),
        ("delete cards", &cards.delete),
        ("search cards", &cards.search),
        ("fetch cards", &cards.fetch),
        ("think cards", &cards.think),
        ("skill titles", &titles.skill_names),
        ("workflow titles", &titles.workflow_names),
        ("tool card headers", &presented),
    ] {
        if !values.is_empty() {
            lines.push(format!(
                "    {label}: {}",
                values
                    .iter()
                    .map(|value| display_command(value))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if let Some(separator) = &profile.mcp_title_separator {
        lines.push(format!("    mcp title separator: {}", quoted(separator)));
    }
    if let Some(regex) = &profile.memory_path_regex {
        lines.push(format!(
            "    memory path regex (runs in the browser): {}",
            display_command(regex)
        ));
    }
    if let Some(options) = &profile.free_text_options {
        lines.push(format!(
            "    free-text options (highlighted by {}): {}",
            quoted(&options.selected),
            quoted_list(&options.labels)
        ));
    }
    if let Some(sign_in) = &profile.sign_in {
        let sandbox = sign_in
            .sandbox_command
            .as_deref()
            .map(|command| format!(" (sandboxed: {})", display_command(command)))
            .unwrap_or_default();
        lines.push(format!(
            "    sign-in command shown to the user: {}{sandbox}",
            display_command(&sign_in.command)
        ));
        lines.push(format!(
            "    sign-in API key variable: {}",
            quoted(&sign_in.api_key_env)
        ));
    }
    for hint in &profile.startup_error_hints {
        let docs = hint
            .docs_url
            .as_deref()
            .map(|url| format!(", links to {}", display_command(url)))
            .unwrap_or_default();
        lines.push(format!(
            "    startup error hint on {}: shows {} with body {}{docs}",
            quoted(&hint.pattern),
            quoted(&hint.title),
            quoted(&hint.body)
        ));
    }
    if let Some(wording) = profile.use_agent_wording {
        lines.push(format!(
            "    profile use agent wording: {}",
            if wording { "on" } else { "off" }
        ));
    }
    if let Some(banner) = &profile.startup_banner {
        let when = banner
            .gate
            .as_deref()
            .map(|gate| format!(" (when the text matches {})", quoted(gate)))
            .unwrap_or_default();
        lines.push(format!(
            "    startup banner lines dropped before auto-naming{when}: {}",
            quoted_list(&banner.lines)
        ));
    }
    if profile.declares_execution() {
        lines.extend(execution_consent_lines(profile));
    }
    lines
}

/// The declared execution fields, which the host honors only for a featured or core plugin.
fn execution_consent_lines(profile: &AgentProfileDeclaration) -> Vec<String> {
    let on_off = |on: bool| if on { "on" } else { "off" };
    let mut lines = vec!["    execution (applies only to a featured or core plugin):".to_string()];
    for (label, aliases) in [
        ("clear aliases", &profile.clear_aliases),
        ("compact aliases", &profile.compact_aliases),
    ] {
        if !aliases.is_empty() {
            lines.push(format!("      {label}: {}", aliases.join(", ")));
        }
    }
    if let Some(driven) = profile.clear_requires_driven_reset {
        lines.push(format!("      driven reset: {}", on_off(driven)));
    }
    if let Some(mode) = &profile.yolo_mode_id {
        lines.push(format!("      YOLO mode id: {}", display_command(mode)));
    }
    if let Some(fallback) = profile.legacy_mode_fallback {
        lines.push(format!("      legacy mode fallback: {}", on_off(fallback)));
    }
    lines
}

/// Tools of active declarations that carry hooks or trust, in plugin order.
pub fn hook_declaring_tools(registry: &super::PluginRegistry) -> Vec<String> {
    registry
        .active()
        .flat_map(|plugin| &plugin.manifest.agent_integrations)
        .filter(|entry| entry.command.is_some() && (entry.hooks.is_some() || entry.trust.is_some()))
        .map(|entry| entry.tool.clone())
        .collect()
}

/// Publishes each active declaration's pane rules to the pane detector, so an
/// agent still reads its own screen while no report describes the session.
///
/// A tool two active plugins claim is dropped, because `declared_agent` refuses
/// an ambiguous declaration and a pane verdict for such a row would name a
/// provider the host did not pick. Claims are counted over every applicable
/// declaration, not only the ones carrying rules, so a claim without rules still
/// makes the name ambiguous.
pub(super) fn install_pane_rules(registry: &super::PluginRegistry) {
    let mut claims: HashMap<&str, usize> = HashMap::new();
    let mut declared: Vec<(&str, &str, Vec<crate::tmux::detect::DeclaredRule>)> = Vec::new();
    for plugin in registry.active() {
        for entry in &plugin.manifest.agent_integrations {
            if entry.command.is_none()
                || reserved_builtin(&entry.tool).is_some()
                || !launch_declaration_applies(plugin, entry)
            {
                continue;
            }
            *claims.entry(entry.tool.as_str()).or_default() += 1;
            // Oh My Pi's declared pane rules only cover the ask-form dialog from 0.9.1; older
            // plugins' rules read an open dialog as idle and let a prompt be typed into it.
            // Treat those versions as having no declared rules, so the screen stays undecided.
            if entry.tool == "omp"
                && plugin.id() == "agent-of-empires.omp"
                && version_less_than(&plugin.manifest.version, "0.9.1")
            {
                continue;
            }
            let Some(pane) = entry
                .detection
                .as_ref()
                .and_then(|detection| detection.pane.as_ref())
            else {
                continue;
            };
            let rules = pane.iter().filter_map(pane_rule).collect();
            declared.push((entry.tool.as_str(), plugin.id(), rules));
        }
    }
    crate::tmux::detect::install_declared_pane_rules(
        declared
            .into_iter()
            .filter(|(tool, _, _)| claims[tool] == 1)
            .map(|(tool, plugin, rules)| (tool.to_string(), plugin.to_string(), rules))
            .collect(),
    );
}

fn pane_rule(
    rule: &aoe_plugin_api::agent_integration::AgentPaneRuleDeclaration,
) -> Option<crate::tmux::detect::DeclaredRule> {
    use aoe_plugin_api::agent_integration::PaneRuleMatcher;
    let (contains, regex) = match rule.matcher().ok()? {
        PaneRuleMatcher::Contains(text) => (Some(text.to_string()), None),
        PaneRuleMatcher::Regex(text) => (None, Some(text.to_string())),
    };
    Some(crate::tmux::detect::DeclaredRule {
        status: session_status(rule.status),
        contains,
        regex,
    })
}

/// Resolve a unique plugin-provided agent launch command.
pub fn agent_command<'a>(
    tool: &str,
    custom_names: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let agent = declared_agent(super::registry(), tool, custom_names)?;
    tracing::debug!(
        target: "plugin.agents",
        tool,
        plugin = agent.plugin_id(),
        "resolved plugin-provided agent command"
    );
    agent.contribution().command.clone()
}

fn eligible(instance: &Instance) -> bool {
    eligible_at(instance, instance.status)
}

fn eligible_at(instance: &Instance, status: crate::session::Status) -> bool {
    !instance.is_structured()
        && !instance.is_archived()
        && !matches!(
            status,
            crate::session::Status::Stopped
                | crate::session::Status::Deleting
                | crate::session::Status::Creating
        )
}

/// Whether a plugin owns this session's status the way `owned_status` decides, including
/// while its configuration or report is unavailable. `alias` is the detection alias.
/// `status` is the one being shown, which the row may have moved past, as when a Stop
/// follows a notified Idle.
pub(crate) fn owns_status(
    instance: &Instance,
    alias: &str,
    status: crate::session::Status,
) -> bool {
    if !eligible_at(instance, status) {
        return false;
    }
    // A below-floor OMP plugin (below 0.9.1) has no declared pane rules, so a session
    // with no usable report must not count as detected: shown_status falls back and
    // bubbles do not read Idle. A session with a fresh report stays owned, because
    // the report is the better signal. The floor applies to whatever provider claims
    // the tool or its detection alias, covering sessions without a launch declaration
    // and aliased wrappers too.
    let registry = super::registry();
    // Resolve the own provider first; consult the alias only when the tool is unclaimed,
    // so a tool with its own non-OMP provider is not misread through an aliased OMP plugin.
    let own_claim = provider(&registry, &instance.tool);
    let below_floor_omp = match own_claim {
        Ok(Some(plugin)) => {
            plugin.id() == "agent-of-empires.omp"
                && version_less_than(&plugin.manifest.version, "0.9.1")
        }
        Ok(None) => provider(&registry, alias)
            .ok()
            .flatten()
            .is_some_and(|plugin| {
                plugin.id() == "agent-of-empires.omp"
                    && version_less_than(&plugin.manifest.version, "0.9.1")
            }),
        Err(_) => false,
    };
    if below_floor_omp {
        // Report usability must not depend on the row's current status: a session
        // notified Idle whose row is already Stopped still owns its report.
        let mut probe = instance.clone();
        probe.status = crate::session::Status::Idle;
        let has_usable_report = owned_status(&probe, false)
            .map(|(_, reported)| reported)
            .unwrap_or(false);
        if !has_usable_report {
            return false;
        }
    }
    let claim = provider(&registry, &instance.tool);
    if !takeover_allows_provider(instance, claim.as_ref().ok().copied().flatten()) {
        return false;
    }
    match claim {
        Ok(None) if alias == instance.tool => false,
        Ok(None) => match provider(&registry, alias) {
            Ok(None) => false,
            Ok(Some(_)) => true,
            // Two claims on a custom wrapper's alias leave nothing to read.
            Err(_) => custom_ownership(instance, &instance.tool) != CustomOwnership::Custom,
        },
        // A custom wrapper under the plugin's name is a different program, so the pane decides.
        _ => custom_ownership(instance, &instance.tool) != CustomOwnership::Custom,
    }
}

/// Whether the session's declared agent reports a running turn through hooks, so its
/// Idle is a hook write rather than the pane fallback's guess.
pub(crate) fn declares_hook_status(instance: &Instance) -> bool {
    if instance.is_structured() || !instance.may_be_declared() {
        return false;
    }
    let Ok(config) = effective_config(instance) else {
        return false;
    };
    if !config.session.agent_hooks {
        return false;
    }
    instance
        .declared_agent_in(&config.session)
        .is_some_and(|agent| {
            agent.contribution().hooks.as_ref().is_some_and(|hooks| {
                hooks
                    .events
                    .iter()
                    .any(|event| event.status == Some(AgentHookStatus::Running))
            })
        })
}

pub fn configured(instance: &Instance) -> bool {
    configured_for(instance, false)
}

/// Whether an approved integration owns replies, even when its report is unavailable.
pub fn replies_configured(instance: &Instance) -> bool {
    configured_for(instance, true)
}

/// Whether an approved integration declares that it feeds this Session's pane transcript, which
/// is what makes the structured surface of a pane runtime drawable. Deliberately not gated on
/// live status: a stopped or archived pane keeps the turns it recorded, and `acp_replay` reads
/// them, so discovery has to outlast the process. A `custom_agents` entry for the tool launches
/// another program, which feeds nothing.
pub fn transcript_provided(instance: &Instance) -> bool {
    transcript_provider(instance).is_some_and(|agent| {
        agent.has_capability(super::session_rpc::CAP_SESSION_TRANSCRIPT_PROVIDE)
    })
}

/// Where the session's effective configuration leaves a tool name.
///
/// A blank command is not a selection: the plugin still supplies the launch.
/// An unreadable configuration is neither state, and must fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CustomOwnership {
    /// The configuration launches a custom command under this name.
    Custom,
    /// The configuration leaves the name to the plugin.
    Plugin,
    /// The configuration could not be read.
    Unavailable,
}

/// Whether this profile's configuration launches its own command under `tool`, so a
/// plugin's declared pane rules would describe a different program. A configuration
/// that cannot be read may hide such an entry, so it counts as one.
///
/// Only `custom_agents` counts. An `agent_command_override` usually wraps the same
/// agent (`nono run -- opencode`), and [`custom_ownership`] grants a plugin status for
/// that session, so withdrawing the rules for an override would leave a wrapped session
/// with no report reading `idle` while the agent works.
pub(crate) fn profile_launches_own_command(profile: &str, tool: &str) -> bool {
    config_for_profile(profile).map_or(true, |config| {
        config
            .session
            .custom_agents
            .get(tool)
            .is_some_and(|command| !command.trim().is_empty())
    })
}

fn custom_ownership(instance: &Instance, tool: &str) -> CustomOwnership {
    match effective_config(instance) {
        Ok(config) => {
            if config
                .session
                .custom_agents
                .get(tool)
                .is_some_and(|command| !command.trim().is_empty())
            {
                CustomOwnership::Custom
            } else {
                CustomOwnership::Plugin
            }
        }
        Err(()) => CustomOwnership::Unavailable,
    }
}

/// The repo layer is deliberately absent. Repo `custom_agents` merges to empty,
/// so it cannot change ownership, while reading it opens a git repository per
/// call and would let a malformed repo file fail a proven decision closed.
pub(crate) fn effective_config(
    instance: &Instance,
) -> Result<std::sync::Arc<crate::session::Config>, ()> {
    config_for_profile(&instance.effective_profile())
}

fn config_for_profile(profile: &str) -> Result<std::sync::Arc<crate::session::Config>, ()> {
    crate::session::config::profile_config::resolved_config(profile).map_err(|_| ())
}

/// Whether an approved integration owns replies. Only a readable configuration
/// that leaves the name to the plugin grants them: with an unreadable profile a
/// same-name custom wrapper must keep its terminal approval keys.
fn configured_for(instance: &Instance, replies: bool) -> bool {
    eligible(instance)
        // The registry decides whether any plugin can want this session, so the
        // configuration is only read once one does.
        && super::registry().active().any(|plugin| {
            takeover_allows_provider(instance, Some(plugin))
                &&
            plugin
                .manifest
                .capabilities
                .iter()
                .any(|c| c.as_str() == "session.integration")
                && plugin
                    .manifest
                    .agent_integrations
                    .iter()
                    .any(|entry| entry.tool == instance.tool && (!replies || entry.replies))
        })
        && custom_ownership(instance, &instance.tool) == CustomOwnership::Plugin
}

/// Return a fresh verified provider snapshot when available.
pub fn snapshot(instance: &Instance) -> Option<AgentIntegrationSnapshot> {
    if !eligible(instance) {
        return None;
    }
    let registry = super::registry();
    let plugin = provider(&registry, &instance.tool).ok()??;
    if !takeover_allows_provider(instance, Some(plugin)) {
        return None;
    }
    read_snapshot(
        &instance.id,
        &instance.tool,
        plugin,
        instance.is_sandboxed(),
        active_launch(instance),
    )
    .ok()
    .flatten()
}

/// The launch a sandboxed report has to name.
///
/// A launch with a native execution records its id there. One AoE prepared
/// without an execution, such as a declared command it runs as a wrapper, mints
/// an id into `sandbox_launch` and exports the same id as `AOE_SESSION_SOURCE`,
/// so its reports bind to it rather than to the freshness bound alone.
pub(crate) fn active_launch(instance: &Instance) -> Option<&str> {
    instance
        .active_execution
        .as_ref()
        .map(|execution| execution.launch_id.as_str())
        .or_else(|| {
            instance
                .sandbox_launch
                .as_ref()
                .map(|launch| launch.launch_id.as_str())
        })
}

pub(crate) fn session_status(status: AgentIntegrationStatus) -> crate::session::Status {
    match status {
        AgentIntegrationStatus::Running => crate::session::Status::Running,
        AgentIntegrationStatus::Waiting => crate::session::Status::Waiting,
        AgentIntegrationStatus::Idle => crate::session::Status::Idle,
        AgentIntegrationStatus::Error => crate::session::Status::Error,
    }
}
pub(crate) fn session_status_override(
    configured: bool,
    pane_dead: bool,
    status: Option<AgentIntegrationStatus>,
) -> Option<crate::session::Status> {
    if !configured {
        None
    } else if pane_dead {
        Some(crate::session::Status::Error)
    } else {
        Some(status.map_or(crate::session::Status::Unknown, session_status))
    }
}

/// Detection rule for a status the integration reported itself.
pub(crate) const OWNED_RULE: &str = "agent_integration";

/// Detection rule for an owned status with no readable report.
pub(crate) const OWNED_UNAVAILABLE_RULE: &str = "agent_integration_unavailable";

/// Whether the launch is too recent for a provider to have published yet. A
/// report older than [`REPORT_MAX_AGE`] is stale, so the same window bounds how
/// long an absent one is expected.
fn in_launch_gap(instance: &Instance) -> bool {
    instance
        .capture_started_at
        .is_some_and(|started| started.elapsed().is_ok_and(|age| age < REPORT_MAX_AGE))
}

fn takeover_allows_provider(instance: &Instance, provider: Option<&super::LoadedPlugin>) -> bool {
    let Some(owner) = instance.launch_declaration.as_ref().filter(|owner| {
        super::bundled_agents::host_terminal_provider(&instance.tool) == Some(owner.plugin.as_str())
    }) else {
        return true;
    };
    provider.is_some_and(|plugin| {
        plugin.id() == owner.plugin
            && plugin.manifest.agent_integrations.iter().any(|entry| {
                entry.tool == instance.tool
                    && entry.command.as_deref() == Some(owner.command.as_str())
            })
    })
}

/// Whether `version` is older than `min_version` (compared with `semver`,
/// so `0.10.0` is not older than `0.9.1`).
pub(crate) fn version_less_than(version: &str, min_version: &str) -> bool {
    let parse = |value: &str| semver::Version::parse(value.trim().trim_start_matches('v')).ok();
    match (parse(version), parse(min_version)) {
        (Some(left), Some(right)) => left < right,
        _ => false,
    }
}

/// Whether the declaration that owns `tool` reads panes when it has no report.
fn declares_pane_fallback(plugin: &super::LoadedPlugin, tool: &str) -> bool {
    plugin.manifest.agent_integrations.iter().any(|entry| {
        entry.tool == tool
            && entry
                .detection
                .as_ref()
                .is_some_and(|detection| detection.mode.reads_pane())
    })
}

/// Resolve ownership and the report against one registry snapshot.
pub(crate) fn owned_status(
    instance: &Instance,
    pane_dead: bool,
) -> Option<(crate::session::Status, bool)> {
    if !eligible(instance) {
        return None;
    }
    let registry = super::registry();
    let own_claim = provider(&registry, &instance.tool);
    if !takeover_allows_provider(instance, own_claim.as_ref().ok().copied().flatten()) {
        return None;
    }
    let alias = crate::tmux::status_rules::detection_tool(
        &instance.source_profile,
        &instance.tool,
        &instance.detect_as,
    );
    let alias_claim = match own_claim {
        Ok(None) => provider(&registry, &alias),
        _ => Ok(None),
    };
    // Report each ambiguous name once, whichever branch consumes it.
    if let Err(error) = &own_claim {
        warn_ambiguous(&instance.tool, error);
    }
    if let Err(error) = &alias_claim {
        warn_ambiguous(&alias, error);
    }
    if matches!(&own_claim, Ok(None)) && matches!(&alias_claim, Ok(None)) {
        // No plugin claims this session under either name, so nothing can grant
        // it status: the per-tick path for an undeclared session reads no
        // configuration at all.
        return None;
    }
    let own = custom_ownership(instance, &instance.tool);
    // A custom wrapper is a different program from the declaration, so a plugin
    // claiming its own name has no report to give, and two claims on its
    // detection alias leave nothing to read either. Both keep the wrapper's
    // pane rules rather than reading as plugin-owned `Unknown`. A wrapper
    // detected as another, unambiguous provider still answers through that alias.
    if own == CustomOwnership::Custom && (!matches!(&own_claim, Ok(None)) || alias_claim.is_err()) {
        return None;
    }
    let (tool, plugin) = match own_claim {
        Ok(Some(plugin)) => (instance.tool.as_str(), Ok(Some(plugin))),
        Ok(None) => match alias_claim {
            // A `custom_agents` entry names the sessions it applies to, so one for
            // the alias selects a command for sessions *named* that alias, not for
            // this differently named session. Alias authority is status-only, and
            // the own-name collision was already rejected above.
            Ok(Some(plugin)) => (alias.as_ref(), Ok(Some(plugin))),
            Ok(None) => (instance.tool.as_str(), Ok(None)),
            Err(error) => (instance.tool.as_str(), Err(error)),
        },
        Err(error) => (instance.tool.as_str(), Err(error)),
    };
    if own == CustomOwnership::Unavailable {
        // An unreadable configuration may hide a same-name custom wrapper, so a
        // real claim stays owned-but-unavailable instead of reaching the pane.
        return match plugin {
            Ok(Some(_)) | Err(_) => {
                session_status_override(true, pane_dead, None).map(|status| (status, false))
            }
            Ok(None) => None,
        };
    }
    let plugin = match plugin {
        Ok(Some(plugin)) => Some(plugin),
        Ok(None) => return None,
        // Ambiguous claims are owned but unreadable.
        Err(_) => None,
    };
    let report = if pane_dead {
        None
    } else {
        let read = plugin.and_then(|plugin| {
            match read_report(
                &instance.id,
                tool,
                plugin,
                instance.is_sandboxed(),
                active_launch(instance),
            ) {
                Ok(read) => Some(read),
                Err(failure) => {
                    warn_unusable_report(&instance.id, tool, &failure);
                    None
                }
            }
        });
        match read {
            Some(ReportRead::Snapshot(report)) => Some(report),
            // The provider is not the one the declaration describes, so its
            // reports cannot be interpreted. Pane rules stay authoritative.
            Some(ReportRead::UnsupportedVersion { version, declared }) => {
                warn_unsupported_provider(tool, &version, &declared);
                return None;
            }
            Some(ReportRead::Absent) => {
                // A provider publishes just after its launch, so this gap is the
                // normal state and not something to warn about.
                if !in_launch_gap(instance) {
                    warn_unusable_report(
                        &instance.id,
                        tool,
                        &ReportFailure::missing("no report for this launch"),
                    );
                }
                None
            }
            None => None,
        }
    };
    // A sandboxed provider publishes through the session's bind-mounted hook
    // directory. A container built before that mount existed, or a provider
    // that has not written yet, leaves the pane rules authoritative instead of
    // owning the status as unavailable. A declaration that asked for pane rules
    // keeps them on the host too.
    if report.is_none()
        && !pane_dead
        && (instance.is_sandboxed()
            || plugin.is_some_and(|plugin| declares_pane_fallback(plugin, tool)))
    {
        return None;
    }
    session_status_override(true, pane_dead, report.as_ref().map(|report| report.status))
        .map(|status| (status, report.is_some()))
}

/// Why a declared integration has no usable report.
///
/// A missing, stale, and rejected report all leave the session on the same
/// owned `Unknown`, and each needs a different fix, so they are never collapsed
/// into one "unavailable".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReportFailureKind {
    /// The provider has published nothing for this launch.
    Missing,
    /// A report exists but no longer describes the running provider.
    Stale,
    /// A report exists but cannot be trusted as this session's.
    Rejected,
}

impl ReportFailureKind {
    fn label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Stale => "stale",
            Self::Rejected => "rejected",
        }
    }

    fn remedy(self) -> &'static str {
        match self {
            Self::Missing => "start the session and let its provider publish a report",
            Self::Stale => "restart the session so its provider republishes",
            Self::Rejected => "remove the report and let this session's provider publish a new one",
        }
    }
}

/// One unusable read. Its message is the same detail the reply path reports, so
/// a refused reply and the daemon log never disagree about a report.
#[derive(Debug)]
struct ReportFailure {
    kind: ReportFailureKind,
    detail: String,
}

impl ReportFailure {
    fn missing(detail: impl std::fmt::Display) -> Self {
        Self::new(ReportFailureKind::Missing, detail)
    }

    fn stale(detail: impl std::fmt::Display) -> Self {
        Self::new(ReportFailureKind::Stale, detail)
    }

    fn rejected(detail: impl std::fmt::Display) -> Self {
        Self::new(ReportFailureKind::Rejected, detail)
    }

    /// `{:#}` keeps an anyhow chain, so a refused report still names the serde
    /// cause or the openat errno instead of only the outer context.
    fn new(kind: ReportFailureKind, detail: impl std::fmt::Display) -> Self {
        Self {
            kind,
            detail: format!("{detail:#}"),
        }
    }
}

impl std::fmt::Display for ReportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ReportFailure {}

/// Owner, mode and size rules for a report or a durable reply.
///
/// A sandboxed provider runs inside the container, where the writing uid is the
/// container's (root in the AoE images), and on rootful Linux the host sees
/// that uid unchanged. Only root can create a root-owned file, and root can
/// already write any session's status, so this admits no writer that could not
/// spoof one already.
fn check_file_shape(
    meta: &std::fs::Metadata,
    sandboxed: bool,
) -> std::result::Result<(), ReportFailure> {
    let owner = meta.uid();
    if owner != nix::unistd::geteuid().as_raw() && !(sandboxed && owner == 0) {
        return Err(ReportFailure::rejected(
            "integration report has another owner",
        ));
    }
    // A root-owned 0600 file is unreadable to a non-root host, so a sandboxed
    // report may also be 0644. The enclosing 0700 directory keeps it private.
    let mode = meta.mode() & 0o7777;
    if mode != 0o600 && !(sandboxed && mode == 0o644) {
        return Err(ReportFailure::rejected(
            "integration report must be mode 0600 or 0644",
        ));
    }
    if meta.len() > MAX_REPORT_BYTES as u64 {
        return Err(ReportFailure::rejected(
            "integration report exceeds size limit",
        ));
    }
    Ok(())
}

/// Owner, mode, size and freshness rules for a report.
///
/// The report's pid is a container-namespace (or VM) pid, so the freshness
/// bound is what proves it is live there.
fn check_file(meta: &std::fs::Metadata, sandboxed: bool) -> std::result::Result<(), ReportFailure> {
    check_file_shape(meta, sandboxed)?;
    let modified = meta.modified().map_err(ReportFailure::rejected)?;
    if !modified.elapsed().is_ok_and(|age| age <= REPORT_MAX_AGE) {
        return Err(ReportFailure::stale("integration report expired"));
    }
    Ok(())
}

/// Durable replies outlive the report window so recovery after a restart still
/// finds them; only the owner, mode and size checks apply.
fn check_reply_file(
    meta: &std::fs::Metadata,
    sandboxed: bool,
) -> std::result::Result<(), ReportFailure> {
    check_file_shape(meta, sandboxed)
}

/// One read of an integration report.
///
/// "The running provider is not the one the declaration describes" is kept
/// apart from "there is no usable report": the first leaves the session to
/// pane detection, because the report cannot describe that provider, while the
/// second is an owned `Unknown`.
#[derive(Debug)]
enum ReportRead {
    Absent,
    Snapshot(AgentIntegrationSnapshot),
    UnsupportedVersion {
        version: String,
        declared: Vec<String>,
    },
}

fn read_snapshot(
    instance_id: &str,
    tool: &str,
    plugin: &super::LoadedPlugin,
    sandboxed: bool,
    launch: Option<&str>,
) -> Result<Option<AgentIntegrationSnapshot>> {
    Ok(
        match read_report(instance_id, tool, plugin, sandboxed, launch)? {
            ReportRead::Snapshot(report) => Some(report),
            ReportRead::Absent | ReportRead::UnsupportedVersion { .. } => None,
        },
    )
}

fn read_report(
    instance_id: &str,
    tool: &str,
    plugin: &super::LoadedPlugin,
    sandboxed: bool,
    launch: Option<&str>,
) -> std::result::Result<ReportRead, ReportFailure> {
    let Some(dir) =
        dir_guard::open_instance_dir_read_only(instance_id).map_err(ReportFailure::rejected)?
    else {
        return Ok(ReportRead::Absent);
    };
    let leaf = format!("integration-{}.json", plugin.id());
    let Some((meta, bytes)) =
        dir_guard::read_file_with_metadata_at(dir.as_fd(), &leaf, MAX_REPORT_BYTES + 1)
            .map_err(ReportFailure::rejected)?
    else {
        // The read collapses an absent leaf with a symlink or a directory; the
        // last two exist and can never be a report, so they are rejected rather
        // than read as a report that has not arrived yet.
        return match dir_guard::leaf_is_irregular(dir.as_fd(), &leaf)
            .map_err(ReportFailure::rejected)?
        {
            true => Err(ReportFailure::rejected(
                "integration report is not a regular file",
            )),
            false => Ok(ReportRead::Absent),
        };
    };
    check_file(&meta, sandboxed)?;
    if bytes.len() > MAX_REPORT_BYTES {
        return Err(ReportFailure::rejected(
            "integration report exceeds size limit",
        ));
    }
    let mut report: AgentIntegrationSnapshot = serde_json::from_slice(&bytes)
        .context("invalid integration report")
        .map_err(ReportFailure::rejected)?;
    validate_report(&report, instance_id).map_err(ReportFailure::rejected)?;
    // A container pid cannot prove the writer is the pane's current provider, so
    // a sandboxed report names the launch that wrote it and liveness is that
    // match: an earlier launch's fresh report never describes the replacement.
    // A launch AoE minted no id for offers nothing to match, so the freshness
    // bound is the only liveness it has.
    if sandboxed && !launch.is_none_or(|active| report.launch_id.as_deref() == Some(active)) {
        return Err(ReportFailure::rejected(
            "integration report is not for the active launch",
        ));
    }
    let integration = plugin
        .manifest
        .agent_integrations
        .iter()
        .find(|entry| entry.tool == tool)
        .context("provider integration declaration is unavailable")
        .map_err(ReportFailure::rejected)?;
    if !integration.replies {
        report.prompt = None;
    }
    sanitize_prompt(&mut report);
    // Liveness first: an exited writer's report is stale whatever it names, so
    // an incompatible version from it keeps the owned `Unknown` rather than
    // handing the session back to pane rules.
    if !sandboxed && !crate::process::worker::is_pid_alive(report.writer_pid) {
        return Err(ReportFailure::stale("integration writer exited"));
    }
    if integration
        .provider_compat(&report.provider_version)
        .is_err()
    {
        return Ok(ReportRead::UnsupportedVersion {
            version: report.provider_version,
            declared: integration.provider_versions.clone(),
        });
    }
    Ok(ReportRead::Snapshot(report))
}

fn validate_report(r: &AgentIntegrationSnapshot, id: &str) -> Result<()> {
    ensure!(
        r.schema_version == 1 && r.instance_id == id,
        "integration identity mismatch"
    );
    ensure!(
        !r.provider_session_id.is_empty() && r.provider_session_id.len() <= 128,
        "invalid provider session identity"
    );
    ensure!(
        r.writer_pid > 0 && r.writer_pid <= i32::MAX as u32,
        "invalid integration writer PID"
    );
    ensure!(r.reply_keys.len() <= 8, "invalid integration reply keys");
    let mut reply_keys = HashSet::new();
    for key in &r.reply_keys {
        ensure!(
            matches!(
                key.as_str(),
                "F1" | "F2"
                    | "F3"
                    | "F4"
                    | "F5"
                    | "F6"
                    | "F7"
                    | "F8"
                    | "F9"
                    | "F10"
                    | "F11"
                    | "F12"
            ),
            "invalid integration reply key"
        );
        ensure!(reply_keys.insert(key), "duplicate integration reply key");
    }
    Ok(())
}

fn valid_prompt(prompt: &AgentIntegrationPrompt, status: AgentIntegrationStatus) -> bool {
    if status != AgentIntegrationStatus::Waiting
        || prompt.id().is_empty()
        || prompt.id().len() > 256
    {
        return false;
    }
    let AgentIntegrationPrompt::Question { questions, .. } = prompt else {
        return true;
    };
    if questions.is_empty() {
        return false;
    }
    let mut ids = HashSet::new();
    for question in questions {
        if question.id.is_empty() || !ids.insert(&question.id) {
            return false;
        }
        let mut labels = HashSet::new();
        if question
            .options
            .iter()
            .any(|option| option.label.is_empty() || !labels.insert(&option.label))
        {
            return false;
        }
        if question
            .recommended
            .is_some_and(|index| index >= question.options.len())
        {
            return false;
        }
    }
    true
}

fn sanitize_prompt(report: &mut AgentIntegrationSnapshot) {
    if report.reply_keys.is_empty()
        || report
            .prompt
            .as_ref()
            .is_some_and(|prompt| !valid_prompt(prompt, report.status))
    {
        report.prompt = None;
    }
}

fn same_prompt(a: &AgentIntegrationSnapshot, b: &AgentIntegrationSnapshot) -> bool {
    a.instance_id == b.instance_id
        && a.launch_id == b.launch_id
        && a.provider_version == b.provider_version
        && a.provider_session_id == b.provider_session_id
        && a.writer_pid == b.writer_pid
        && a.revision == b.revision
        && a.prompt == b.prompt
        && a.reply_keys == b.reply_keys
}

fn validate_response(
    prompt: &AgentIntegrationPrompt,
    response: &AgentIntegrationResponse,
) -> Result<()> {
    match (prompt, response) {
        (
            AgentIntegrationPrompt::Approval { allow_always, .. },
            AgentIntegrationResponse::Approval { choice },
        ) => {
            ensure!(
                *choice != IntegrationApprovalChoice::AllowAlways || *allow_always,
                "prompt does not offer allow always"
            );
        }
        (
            AgentIntegrationPrompt::Question { questions, .. },
            AgentIntegrationResponse::Question { answers },
        ) => {
            ensure!(
                questions.len() == answers.len(),
                "question answer count changed"
            );
            for (q, answer) in questions.iter().zip(answers) {
                ensure!(q.id == answer.id, "question identity changed");
                let mut selected = HashSet::new();
                for label in &answer.selected_options {
                    ensure!(
                        selected.insert(label) && q.options.iter().any(|o| o.label == *label),
                        "invalid question selection"
                    );
                }
                let custom = answer
                    .custom_input
                    .as_ref()
                    .is_some_and(|s| !s.trim().is_empty());
                if !q.multi {
                    ensure!(
                        answer.selected_options.len() + usize::from(custom) == 1,
                        "single-choice question requires one answer"
                    );
                }
            }
        }
        _ => bail!("prompt type changed"),
    }
    Ok(())
}

/// The reply is published, but the keys that wake the provider failed. Holds the cause.
#[derive(Debug, thiserror::Error)]
#[error("Your answer is saved, but waking the agent failed: {0}.")]
pub struct ReplyNotWoken(pub String);

/// Validate the current provider identity, publish its reply atomically, then send only declared keys.
/// [`ReplyNotWoken`] when only the keys failed.
pub fn respond(
    instance: &Instance,
    expected: &AgentIntegrationSnapshot,
    response: AgentIntegrationResponse,
) -> Result<()> {
    publish_reply(instance, expected, response)?;
    wake_pane(instance, &expected.reply_keys)
}

/// Validate the current provider identity and publish its reply atomically.
///
/// The reply file is what settles the prompt, so a caller that holds the accepted
/// decision records it between this and [`wake_pane`]: a wake that fails must not
/// lose the decision the provider is about to read.
pub fn publish_reply(
    instance: &Instance,
    expected: &AgentIntegrationSnapshot,
    response: AgentIntegrationResponse,
) -> Result<()> {
    ensure!(
        eligible(instance),
        "session does not support provider integration replies"
    );
    let registry = super::registry();
    let plugin = provider(&registry, &instance.tool)?
        .context("provider integration is not enabled and approved")?;
    ensure!(
        takeover_allows_provider(instance, Some(plugin)),
        "session does not support this provider integration"
    );
    // The dialog may have opened while the plugin still owned this name. Only a
    // configuration that still leaves the name to the plugin may send keys.
    let own = custom_ownership(instance, &instance.tool);
    ensure!(
        own == CustomOwnership::Plugin,
        "{} so the provider integration does not own its replies",
        // An unreadable configuration may hide a custom program; say only that.
        match own {
            CustomOwnership::Custom => "a custom program now runs this agent",
            _ => "the configuration is unreadable, so a custom program may now run this agent",
        }
    );
    let current = match read_report(
        &instance.id,
        &instance.tool,
        plugin,
        instance.is_sandboxed(),
        active_launch(instance),
    )? {
        ReportRead::Snapshot(report) => report,
        ReportRead::UnsupportedVersion { version, declared } => bail!(
            "provider version {} is outside the integration's provider_versions ({}); \
             the session keeps pane detection",
            version.escape_default(),
            declared.join(", ")
        ),
        ReportRead::Absent => bail!("provider integration report is unavailable"),
    };
    ensure!(
        same_prompt(expected, &current),
        "prompt changed; reopen the reply dialog"
    );
    let prompt = current
        .prompt
        .as_ref()
        .context("provider no longer has a pending prompt")?;
    validate_response(prompt, &response)?;
    let tmux = crate::tmux::Session::new(&instance.id, &instance.title)?;
    ensure!(
        tmux.exists() && !tmux.is_pane_dead(),
        "target session is not live"
    );
    let nonce = prompt_nonce(&current, prompt);
    let reply = AgentIntegrationReply {
        schema_version: 1,
        instance_id: &current.instance_id,
        provider_session_id: &current.provider_session_id,
        writer_pid: current.writer_pid,
        revision: current.revision,
        prompt_id: prompt.id(),
        nonce: &nonce,
        response_id: uuid::Uuid::new_v4().to_string(),
        response,
    };
    let bytes = serde_json::to_vec(&reply)?;
    ensure!(
        bytes.len() <= MAX_REPORT_BYTES,
        "reply exceeds integration size limit"
    );
    let dir = dir_guard::open_instance_dir(&instance.id)?;
    dir_guard::write_atomic(
        dir.as_fd(),
        &format!("integration-{}.reply.json", plugin.id()),
        &bytes,
    )
}

/// Send the keys a reply's provider declared into its pane.
///
/// [`publish_reply`] checks the target is live before it writes, so a caller that
/// published a reply only has to say whether the pane was woken.
pub fn wake_pane(instance: &Instance, reply_keys: &[String]) -> Result<()> {
    let tokens: Vec<_> = reply_keys
        .iter()
        .map(|name| crate::agents::KeyToken::Named(name))
        .collect();
    crate::tmux::Session::new(&instance.id, &instance.title)?
        .send_key_tokens(&tokens)
        .map_err(|error| ReplyNotWoken(error.to_string()).into())
}

/// The choice a durable reply file already carries for this exact prompt.
///
/// The reply is written before the broker records the decision, so reading it
/// recovers the accepted choice when that record was lost across a restart.
pub fn published_reply_choice(
    instance: &Instance,
    snapshot: &AgentIntegrationSnapshot,
    prompt: &AgentIntegrationPrompt,
) -> Option<IntegrationApprovalChoice> {
    if !eligible(instance) || custom_ownership(instance, &instance.tool) != CustomOwnership::Plugin
    {
        return None;
    }
    let registry = super::registry();
    let plugin = provider(&registry, &instance.tool).ok()??;
    let dir = dir_guard::open_instance_dir_read_only(&instance.id).ok()??;
    let leaf = format!("integration-{}.reply.json", plugin.id());
    let (meta, bytes) =
        dir_guard::read_file_with_metadata_at(dir.as_fd(), &leaf, MAX_REPORT_BYTES + 1).ok()??;
    if bytes.len() > MAX_REPORT_BYTES {
        return None;
    }
    check_reply_file(&meta, instance.is_sandboxed()).ok()?;
    let reply: StoredReply = serde_json::from_slice(&bytes).ok()?;
    if reply.schema_version != 1
        || reply.response_id.is_empty()
        || reply.instance_id != snapshot.instance_id
        || reply.provider_session_id != snapshot.provider_session_id
        || reply.writer_pid != snapshot.writer_pid
        || reply.revision != snapshot.revision
        || reply.prompt_id != prompt.id()
        || reply.nonce.is_empty()
        || reply.nonce != prompt_nonce(snapshot, prompt)
    {
        return None;
    }
    validate_response(prompt, &reply.response).ok()?;
    match reply.response {
        AgentIntegrationResponse::Approval { choice } => Some(choice),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReply {
    schema_version: u32,
    instance_id: String,
    provider_session_id: String,
    writer_pid: u32,
    revision: u64,
    prompt_id: String,
    #[serde(default)]
    nonce: String,
    response_id: String,
    response: AgentIntegrationResponse,
}

/// Prefix of the nonce a pane prompt is published and answered under.
pub const PANE_NONCE_PREFIX: &str = "pane-";

/// The nonce a pane prompt is published and answered under.
///
/// It is derived from every field `same_prompt` compares, so one answer names one
/// exact prompt however many Clients saw it, and an answer from a replaced launch,
/// a changed provider or a changed approval is refused rather than written blind.
/// Both the Daemon and a Client that read the snapshot compute the same value, so
/// no nonce is stored between publishing and answering, and a prompt id needs no
/// URL escaping.
pub fn prompt_nonce(
    snapshot: &AgentIntegrationSnapshot,
    prompt: &AgentIntegrationPrompt,
) -> String {
    let identity = serde_json::json!([
        snapshot.instance_id,
        snapshot.launch_id,
        snapshot.provider_version,
        snapshot.provider_session_id,
        snapshot.writer_pid,
        snapshot.revision,
        prompt,
        snapshot.reply_keys,
    ]);
    let identity = serde_json::to_vec(&identity).unwrap_or_default();
    let digest = aoe_plugin_api::PluginManifest::hash_bytes(&identity);
    let digest = digest.strip_prefix("sha256:").unwrap_or(&digest);
    format!("{PANE_NONCE_PREFIX}{}", &digest[..32])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn version_less_than_uses_semver_ordering() {
        assert!(version_less_than("0.9.0", "0.9.1"));
        assert!(!version_less_than("0.9.1", "0.9.1"));
        assert!(!version_less_than("0.10.0", "0.9.1"));
        assert!(version_less_than("0.9.0-rc.1", "0.9.0"));
        assert!(!version_less_than("not-a-version", "0.9.1"));
    }

    use std::time::SystemTime;

    fn declared_extension_sidecar(host: &str, sandbox: &str) -> super::DeclaredAgent {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(&format!(
            r#"
id = "acme.sidecar"
name = "Sidecar"
version = "1.0.0"
api_version = 34
[[agent_integrations]]
tool = "example-helper"
command = "example-helper"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"
[agent_integrations.launch.capture]
backend = "extension_sidecar"
host = "{host}"
sandbox = "{sandbox}"
"#
        ))
        .unwrap();
        let registry = std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(vec![
            super::super::LoadedPlugin {
                manifest,
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: super::super::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            },
        ]));
        declared_agent(registry, "example-helper", std::iter::empty()).unwrap()
    }

    fn pane_rule_plugins(declarations: &[(&str, &str)]) -> Vec<super::super::LoadedPlugin> {
        declarations
            .iter()
            .map(|(id, detection)| super::super::LoadedPlugin {
                manifest: toml::from_str(&format!(
                    r#"
id = "{id}"
name = "Panes"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "helper"
command = "helper"
provider_versions = [">=1.0.0"]
{detection}
"#
                ))
                .unwrap(),
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: super::super::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            })
            .collect()
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn declared_pane_rules_read_the_screen_while_no_report_arrives() {
        let _registry = super::super::install_test_registry(pane_rule_plugins(&[(
            "acme.panes",
            r#"
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "waiting"
contains = "proceed?"
[[agent_integrations.detection.pane]]
status = "running"
contains = "working"
"#,
        )]));

        assert!(crate::tmux::has_pane_detector("pane-rules-test", "helper"));
        let plan = crate::tmux::DetectionPlan::for_manifest("pane-rules-test", "helper", "helper")
            .expect("a declaration with pane rules gives its agent a detector");
        for (screen, expected) in [
            ("Working (5s)\nproceed?", crate::session::Status::Waiting),
            ("working (5s)", crate::session::Status::Running),
            ("plain command output", crate::session::Status::Idle),
        ] {
            let detection = plan.detect(screen, &crate::tmux::Observation::new("", None));
            assert_eq!(detection.status, Some(expected), "{screen}");
        }
        assert_eq!(
            crate::tmux::status_detection::detect_status_from_content_in(
                "pane-rules-test",
                "proceed?",
                "helper"
            ),
            crate::session::Status::Waiting,
            "a one-shot capture reads the same declared rules"
        );
    }

    /// Installs a takeover of `claude` that declares the bundled store, with `launch`
    /// as the body of its launch table.
    pub(crate) fn take_over_claude_with_its_store(
        launch: &str,
    ) -> crate::plugin::TestRegistryGuard {
        let mut plugins = takeover_plugin("aoe.takeover", "claude", true, false);
        plugins[0].manifest = aoe_plugin_api::PluginManifest::from_toml_str(&format!(
            r#"
id = "aoe.takeover"
name = "Takeover"
version = "1.0.0"
api_version = 75
[[agent_integrations]]
tool = "claude"
command = "claude"
[agent_integrations.launch]
{launch}
[agent_integrations.store]
config_dir_env = "CLAUDE_CONFIG_DIR"
default_dir = ".claude"
transcript = "projects/{{cwd}}/{{id}}.jsonl"
"#
        ))
        .unwrap();
        let guard = crate::plugin::install_test_registry(plugins);
        // The takeover applies: the built-in is no longer listed.
        assert!(crate::agents::get_agent("claude").is_none());
        guard
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn declared_omp_pane_rules_need_the_0_9_1_floor() {
        let omp = |version: &str| super::super::LoadedPlugin {
            manifest: toml::from_str(&format!(
                r#"
id = "agent-of-empires.omp"
name = "OMP"
version = "{version}"
api_version = 46
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "omp"
command = "omp-next"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "plugin-says-busy"
"#
            ))
            .unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        };

        // Older plugins' declared rules miss the OMP ask-form dialog, so the floor keeps their
        // pane rules out and the screen stays undecided.
        let _registry = super::super::install_test_registry(vec![omp("0.9.0")]);
        assert!(
            crate::tmux::detect::declared_pane_rules().is_empty(),
            "0.9.0 OMP panel rules are below the floor"
        );
        drop(_registry);

        let _registry = super::super::install_test_registry(vec![omp("0.9.1")]);
        assert!(
            !crate::tmux::detect::declared_pane_rules().is_empty(),
            "0.9.1 OMP pane rules are installed"
        );
    }

    fn below_floor_omp_plugin() -> super::super::LoadedPlugin {
        super::super::LoadedPlugin {
            manifest: toml::from_str(
                r#"
id = "agent-of-empires.omp"
name = "OMP"
version = "0.9.0"
api_version = 46
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "omp"
command = "omp-next"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "plugin-says-busy"
"#,
            )
            .unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }
    }

    fn write_integration_report(instance_id: &str, status: AgentIntegrationStatus) {
        let dir = crate::hooks::dir_guard::open_instance_dir(instance_id).unwrap();
        let report = AgentIntegrationSnapshot {
            schema_version: 1,
            instance_id: instance_id.into(),
            provider_version: "18.11.1".into(),
            provider_session_id: "provider-session".into(),
            writer_pid: std::process::id(),
            launch_id: None,
            revision: 1,
            status,
            reply_keys: vec![],
            prompt: None,
        };
        crate::hooks::dir_guard::write_atomic(
            dir.as_fd(),
            "integration-agent-of-empires.omp.json",
            &serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn owns_status_skips_below_floor_omp_without_a_report() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let app = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(app.path());
        let _registry = super::super::install_test_registry(vec![below_floor_omp_plugin()]);
        let project = tempfile::tempdir().unwrap();
        let instance = |id: &str, tool: &str, detect_as: &str| {
            let mut instance = crate::session::Instance::new(id, project.path().to_str().unwrap());
            instance.id = id.into();
            instance.tool = tool.into();
            instance.detect_as = detect_as.into();
            instance.status = crate::session::Status::Idle;
            instance
        };
        // Direct OMP and an `agent_detect_as = omp` wrapper have no rules below
        // the floor, so without a report neither counts as detected.
        for (instance, alias) in [
            (instance("host-test", "omp", ""), "omp"),
            (instance("alias-test", "my-omp", "omp"), "omp"),
        ] {
            assert!(
                !crate::plugin::agent_integration::owns_status(&instance, alias, instance.status),
                "{}",
                instance.tool
            );
            // A fresh report makes the session owned again.
            write_integration_report(&instance.id, AgentIntegrationStatus::Idle);
            assert!(
                crate::plugin::agent_integration::owns_status(&instance, alias, instance.status),
                "{}",
                instance.tool
            );
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn owns_status_keeps_own_provider_over_below_floor_omp_alias() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let app = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(app.path());
        let mut plugins = vec![below_floor_omp_plugin()];
        plugins.extend(takeover_plugin(
            "acme.own-provider",
            "own-agent",
            true,
            false,
        ));
        let _registry = super::super::install_test_registry(plugins);
        let project = tempfile::tempdir().unwrap();
        let mut instance =
            crate::session::Instance::new("own-host", project.path().to_str().unwrap());
        instance.id = "own-host".into();
        instance.tool = "own-agent".into();
        instance.detect_as = "omp".into();
        instance.status = crate::session::Status::Idle;
        assert!(crate::plugin::agent_integration::owns_status(
            &instance,
            "omp",
            instance.status,
        ));
    }

    pub(crate) fn takeover_plugin(
        id: &str,
        tool: &str,
        enabled: bool,
        pane_rules: bool,
    ) -> Vec<super::super::LoadedPlugin> {
        let detection = if pane_rules {
            r#"
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "plugin-says-busy"
"#
        } else {
            ""
        };
        let mut plugins = pane_rule_plugins(&[(id, "")]);
        plugins[0].manifest = toml::from_str(&format!(
            r#"
id = "{id}"
name = "Takeover"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "{tool}"
command = "{tool}-next"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
{detection}
"#
        ))
        .unwrap();
        plugins[0].enabled = enabled;
        plugins
    }

    /// A takeover's pane rules read a Session only while its recorded owner matches the
    /// approved, enabled declaration; every other Session keeps core's detector.
    #[test]
    #[serial_test::serial(hook_base)]
    fn declared_rules_read_only_the_sessions_their_plugin_launched() {
        use crate::session::Status;
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let declaration = |plugin: &str, command: &str| {
            Some(crate::session::LaunchDeclaration {
                plugin: plugin.into(),
                command: command.into(),
            })
        };
        for tool in ["claude", "omp"] {
            let next = declaration("aoe.takeover", &format!("{tool}-next"));
            // (case, recorded declaration, plugin enabled, pane rules declared, declared rules read)
            for (case, recorded, enabled, pane_rules, wins) in [
                ("matching owner", next.clone(), true, true, true),
                ("no owner", None, true, true, false),
                ("plugin disabled", next.clone(), false, true, false),
                (
                    "command changed",
                    declaration("aoe.takeover", "x"),
                    true,
                    true,
                    false,
                ),
                (
                    "another plugin",
                    declaration("aoe.other", &format!("{tool}-next")),
                    true,
                    true,
                    false,
                ),
                ("no pane rules", next.clone(), true, false, false),
            ] {
                let plugins = takeover_plugin("aoe.takeover", tool, enabled, pane_rules);
                let _registry = super::super::install_test_registry(plugins);
                let mut instance = Instance::new(case, "/tmp");
                instance.tool = tool.into();
                instance.launch_declaration = recorded;
                let screen = "plugin-says-busy";
                let status =
                    crate::tmux::detect_status_from_content_for(&instance, "", screen, tool);
                let expected = if tool == "omp" {
                    enabled && pane_rules
                } else {
                    wins
                };
                assert_eq!(status == Status::Running, expected, "{tool}: {case}");
                let undispatched = crate::tmux::detect_status_from_content_in("", screen, tool);
                let expected_undispatched = if tool == "omp" {
                    enabled && pane_rules
                } else {
                    false
                };
                assert_eq!(
                    undispatched == Status::Running,
                    expected_undispatched,
                    "{tool}: a tool name alone never lets a declaration outrank core"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn only_a_takeover_launch_records_an_owner() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        for (tool, plugin, id, want) in [
            (
                "claude",
                takeover_plugin("aoe.takeover", "claude", true, false),
                "aoe.takeover",
                true,
            ),
            (
                "omp",
                takeover_plugin("aoe.takeover", "omp", true, false),
                "aoe.takeover",
                true,
            ),
            (
                "helper",
                pane_rule_plugins(&[("acme.panes", "")]),
                "acme.panes",
                false,
            ),
            ("claude", Vec::new(), "", false),
        ] {
            let _registry = super::super::install_test_registry(plugin);
            let mut instance = Instance::new("owner", "/tmp");
            instance.tool = tool.into();
            let expected = want.then(|| crate::session::LaunchDeclaration {
                plugin: id.into(),
                command: format!("{tool}-next"),
            });
            let owner = instance
                .declared_agent()
                .and_then(|declared| instance.launch_owner(&declared));
            assert_eq!(owner, expected, "{tool}");
        }
    }

    #[test]
    fn only_a_sandbox_capture_declaration_mounts_the_hook_directory() {
        for (sandbox, publishes) in [("pane_scoped", true), ("unsupported", false)] {
            let agent = declared_extension_sidecar("pane_scoped", sandbox);
            assert_eq!(
                agent.publishes_sandbox_sidecar(),
                publishes,
                "sandbox capture is {sandbox}"
            );
            assert_eq!(
                agent.writes_session_hook_dir(),
                publishes,
                "a host-only declaration reports no status and installs no hooks, \
                 so it has no reason to mount"
            );
        }
    }

    #[test]
    fn borrowed_definition_preserves_generic_omp_contract() {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.capture"
name = "Capture"
version = "1.0.0"
api_version = 72
[[agent_integrations]]
tool = "example-helper"
command = "TOKEN=local example-helper --flag"
[agent_integrations.launch]
oneshot_flag = "-p"
model_flag = "--model"
session_name_flag = "--label"
oneshot_cheap_model = "tiny"
resume_command = "/resume {id}"
aliases = ["other-helper"]
[agent_integrations.launch.yolo]
kind = "flag"
flag = "--auto"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"
[agent_integrations.reply_fallback]
allow = [{ kind = "named", value = "Enter" }]
deny = [{ kind = "literal", value = "n" }]
"#,
        )
        .unwrap();
        let _registry = super::super::install_test_registry(vec![super::super::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);
        let registry = super::super::registry();
        let agent = declared_agent(registry.clone(), "example-helper", std::iter::empty()).unwrap();
        let resume = |sid: &str| {
            agent
                .with_definition(|definition| definition.resume_command_for(sid))
                .flatten()
        };
        assert_eq!(resume("abc-1").as_deref(), Some("/resume abc-1"));
        assert_eq!(resume("a b; rm"), None);
        let mut instance = Instance::new("generic-capture", "/tmp");
        instance.tool = "example-helper".into();
        instance.command = "TOKEN=local example-helper --flag".into();
        agent
            .with_definition(|definition| {
                assert_eq!(definition.name, "example-helper");
                assert_eq!(definition.binary, "example-helper");
                assert!(instance.launch_invokes_resolved_agent_directly(definition));
                assert_eq!(definition.aliases, ["other-helper"]);
                assert_eq!(definition.oneshot_flag, Some("-p"));
                assert_eq!(definition.oneshot_model_flag(), Some("--model"));
                assert_eq!(definition.session_name_flag, Some("--label"));
                assert_eq!(definition.oneshot_cheap_model(), Some("tiny"));
                let capture = definition.session_support.unwrap().capture.unwrap();
                assert_eq!(capture.backend, crate::agents::SessionCaptureBackend::Omp);
                assert_eq!(
                    capture.host,
                    crate::agents::SessionCaptureContext::PaneScoped
                );
                assert_eq!(
                    capture.sandbox,
                    crate::agents::SessionCaptureContext::Unsupported
                );
                assert_eq!(
                    definition.permission_response.unwrap().deny,
                    &[crate::agents::KeyToken::Literal("n")]
                );
            })
            .unwrap();
        assert_eq!(
            resolve_declared_tool(&registry, "other-helper", std::iter::empty()),
            Ok("example-helper".to_string())
        );
        assert_eq!(
            resolve_declared_tool(&registry, "unrelated other-helper", std::iter::empty()),
            Err(None)
        );
        for (name, by_command, by_name) in [
            ("other-helper", true, true),
            ("/tmp/example-helper --arg", true, false),
        ] {
            let resolved = |found: Result<String, _>| found == Ok("example-helper".to_string());
            let tool = resolve_declared_tool(&registry, name, std::iter::empty());
            let named = resolve_declared_name(&registry, name, std::iter::empty());
            assert_eq!(resolved(tool), by_command, "{name}");
            assert_eq!(resolved(named), by_name, "{name}");
        }
        let models = [("example-helper".to_string(), "model x".to_string())]
            .into_iter()
            .collect();
        let argv = crate::session::smart_rename::OneshotAgent::Declared(agent.clone())
            .argv("hello; safe", Some(&models))
            .unwrap();
        assert_eq!(&argv[..2], ["/bin/sh", "-c"]);
        assert_eq!(
            shell_words::split(&argv[2]).unwrap(),
            [
                "exec",
                "env",
                "TOKEN=local",
                "example-helper",
                "--flag",
                "-p",
                "--model",
                "model x",
                "hello; safe"
            ]
        );
    }

    fn candidate<'a>(plugin: &'a str, tool: &'a str, command: &'a str) -> PluginAgent<'a> {
        PluginAgent {
            plugin,
            tool,
            command,
            display_name: tool,
            icon: None,
        }
    }

    #[test]
    fn catalog_suppresses_duplicate_provider_and_custom_or_builtin_collisions() {
        let entries = unique_candidates(
            [
                candidate("plugin-a", "duplicate", "a"),
                candidate("plugin-b", "duplicate", "b"),
                candidate("plugin-c", "builtin-agent", "c"),
                candidate("plugin-d", "custom-agent", "d"),
                candidate("plugin-e", "unique-helper", "e"),
            ],
            ["builtin-agent"],
            ["custom-agent"],
        );
        assert_eq!(entries, [candidate("plugin-e", "unique-helper", "e")]);
    }

    #[test]
    fn builtin_substring_aliases_are_reserved_from_plugins() {
        for tool in ["claude-yolo", "session-agent"] {
            assert!(
                unique_candidates([candidate("plugin", tool, "agent")], [], []).is_empty(),
                "built-in alias should reserve {tool}"
            );
        }
    }

    #[test]
    fn same_prompt_rejects_changed_prompt_content_and_reply_keys() {
        let expected = snapshot();

        let mut changed = expected.clone();
        if let Some(AgentIntegrationPrompt::Approval { title, .. }) = &mut changed.prompt {
            *title = "Different action".into();
        }
        assert!(!same_prompt(&expected, &changed));

        let mut changed = expected.clone();
        changed.reply_keys = vec!["F1".into()];
        assert!(!same_prompt(&expected, &changed));

        let mut expected_question = expected.clone();
        expected_question.prompt = Some(AgentIntegrationPrompt::Question {
            id: "ask".into(),
            title: "Pick a database".into(),
            questions: vec![AgentIntegrationQuestion {
                id: "db".into(),
                question: "Which database?".into(),
                options: vec![AgentIntegrationOption {
                    label: "SQLite".into(),
                    description: Some("Embedded".into()),
                }],
                multi: false,
                recommended: None,
            }],
        });
        let mut changed = expected_question.clone();
        let Some(AgentIntegrationPrompt::Question { questions, .. }) = &mut changed.prompt else {
            unreachable!();
        };
        questions[0].question = "Which database version?".into();
        assert!(!same_prompt(&expected_question, &changed));
    }

    #[test]
    fn check_file_rejects_insecure_mode_and_oversized_reports() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("report.json");

        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(check_file(&std::fs::metadata(&path).unwrap(), false)
            .unwrap_err()
            .to_string()
            .contains("mode 0600"));

        std::fs::write(&path, vec![b'x'; MAX_REPORT_BYTES + 1]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_file(&std::fs::metadata(&path).unwrap(), false)
            .unwrap_err()
            .to_string()
            .contains("size limit"));
    }

    #[test]
    fn check_reply_file_ignores_age_and_keeps_shape_checks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reply.json");
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        assert!(check_reply_file(&std::fs::metadata(&path).unwrap(), false).is_ok());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(check_reply_file(&std::fs::metadata(&path).unwrap(), false)
            .unwrap_err()
            .to_string()
            .contains("mode 0600"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn check_file_rejects_a_report_owned_by_another_user_when_root() {
        use crate::hooks::test_support::{make_alien_owned, privdrop_test_enabled};
        use nix::unistd::chown;
        use std::os::unix::fs::PermissionsExt;

        if !privdrop_test_enabled() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("report.json");
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        make_alien_owned(&path);

        // The sandbox exception widens ownership to root alone, never to another
        // uid, so the same file stays rejected for a sandboxed launch.
        let (rejected, rejected_sandboxed) = (
            check_file(&std::fs::metadata(&path).unwrap(), false),
            check_file(&std::fs::metadata(&path).unwrap(), true),
        );
        chown(
            &path,
            Some(nix::unistd::geteuid()),
            Some(nix::unistd::getegid()),
        )
        .unwrap();
        for rejected in [rejected, rejected_sandboxed] {
            assert!(rejected.unwrap_err().to_string().contains("another owner"));
        }
    }

    /// A pane feed declaration: the grant, plus the integration entry that ties it to a tool.
    fn install_test_transcript_provider(plugin_id: &str, tool: &str) {
        let manifest = format!(
            r#"
id = "{plugin_id}"
name = "Transcript test"
version = "1.0.0"
api_version = {api}
capabilities = ["session.integration", "session.transcript.provide"]

[[agent_integrations]]
tool = "{tool}"
command = "{tool}"
provider_versions = ["^18"]
"#,
            api = aoe_plugin_api::API_VERSION,
        );
        install_test_manifest_with(
            plugin_id,
            &manifest,
            &["session.integration", "session.transcript.provide"],
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_transcript_stays_discoverable_after_the_pane_stops_or_archives() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        install_test_transcript_provider("acme.transcript", "feed-bot");
        super::super::reload_registry();

        let mut instance = Instance::new("feed", temp.path().to_str().unwrap());
        instance.tool = "feed-bot".into();
        instance.status = crate::session::Status::Running;
        assert!(
            transcript_provided(&instance),
            "a running pane is discovered"
        );

        // The turns are on disk, and `acp_replay` reads them at any status, so the surface
        // document must not drop the source when the process does.
        for status in [
            crate::session::Status::Stopped,
            crate::session::Status::Idle,
        ] {
            instance.status = status;
            assert!(transcript_provided(&instance), "{status:?}");
        }
        instance.archived_at = Some(crate::time::Timestamp::now());
        assert!(
            transcript_provided(&instance),
            "an archived pane keeps its recorded turns"
        );

        // A worker records its own transcript, so no declaration advertises one for it.
        let mut worker = instance.clone();
        worker.view = crate::session::View::Structured;
        assert!(!transcript_provided(&worker));
    }

    /// Each gate of `transcript_provided` on its own: a declaration that is missing any
    /// one of them leaves a pane with no transcript source.
    #[test]
    #[serial_test::serial]
    fn a_pane_feed_needs_the_grant_its_tool_entry_and_the_plugin_launch() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("pane-feed-gates");
        install_test_transcript_provider("acme.feed-gates", "feed-bot");
        let without_grant = format!(
            r#"
id = "acme.ungranted-feed"
name = "Ungranted transcript test"
version = "1.0.0"
api_version = {}
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "ungranted-bot"
command = "ungranted-bot"
provider_versions = ["^18"]
"#,
            aoe_plugin_api::API_VERSION
        );
        install_test_manifest_with(
            "acme.ungranted-feed",
            &without_grant,
            &["session.integration"],
        );
        super::super::reload_registry();

        let pane = |tool: &str| {
            let mut instance = Instance::new("feed", temp.path().to_str().unwrap());
            instance.tool = tool.into();
            instance.status = crate::session::Status::Stopped;
            instance
        };
        assert!(transcript_provided(&pane("feed-bot")), "the declared tool");
        assert!(
            !transcript_provided(&pane("undeclared-bot")),
            "no declaration names this tool"
        );
        assert!(
            !transcript_provided(&pane("ungranted-bot")),
            "the integration alone does not grant the feed"
        );

        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("feed-bot".into(), "/opt/custom/feed --serve".into());
        })
        .unwrap();
        assert!(
            !transcript_provided(&pane("feed-bot")),
            "a custom command under the name is a different program"
        );

        // An override wraps the plugin's program, so the pane stays plugin-owned.
        crate::session::update_config(|config| {
            config.session.custom_agents.remove("feed-bot");
            config
                .session
                .agent_command_override
                .insert("feed-bot".into(), "/opt/custom/feed --serve".into());
        })
        .unwrap();
        assert!(
            transcript_provided(&pane("feed-bot")),
            "an override wraps the plugin's program instead of replacing it"
        );
    }

    fn install_test_integration(plugin_id: &str, tool: &str) {
        let manifest = format!(
            r#"
id = "{plugin_id}"
name = "Integration test"
version = "1.0.0"
api_version = 19
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "{tool}"
command = "{tool}"
provider_versions = ["^18"]
replies = true
"#
        );
        install_test_manifest(plugin_id, &manifest);
    }

    /// A status integration that also declares pane rules, so a missing report
    /// leaves the session on its pane.
    fn install_pane_rule_test_integration(plugin_id: &str, tool: &str) {
        let manifest = format!(
            r#"
id = "{plugin_id}"
name = "Integration test"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "{tool}"
command = "{tool}"
provider_versions = ["^18"]

[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "working"
"#
        );
        install_test_manifest(plugin_id, &manifest);
    }

    /// A status integration that also declares an Enter delay, so the pace
    /// resolves through the same declaration as its other launch fields.
    ///
    /// Pair it with a tool name no built-in alias matches: `agent` is a cursor
    /// alias, so a name containing it resolves as a built-in and keeps the table.
    fn install_paced_test_integration(plugin_id: &str, tool: &str, delay_ms: u64) {
        let manifest = format!(
            r#"
id = "{plugin_id}"
name = "Integration test"
version = "1.0.0"
api_version = 22
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "{tool}"
command = "{tool}"
provider_versions = ["^18"]
replies = true

[agent_integrations.launch]
send_keys_enter_delay_ms = {delay_ms}
"#
        );
        install_test_manifest(plugin_id, &manifest);
    }

    fn install_test_manifest(plugin_id: &str, manifest: &str) {
        install_test_manifest_with(plugin_id, manifest, &["session.integration"]);
    }

    fn install_test_manifest_with(plugin_id: &str, manifest: &str, capabilities: &[&str]) {
        use crate::session::{CapabilityGrant, PluginConfig};

        let dir = super::super::plugins_dir().unwrap().join(plugin_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        // A reserved id loads only as a local dev plugin.
        let parsed = aoe_plugin_api::PluginManifest::from_toml_str(manifest).unwrap();
        let reserved = parsed.id.is_reserved_namespace();
        let takeover_policy = TakeoverPolicy::for_manifest(&parsed).digest();
        let env_policy =
            inherited_env_policy(plugin_id, parsed.api_version, &parsed.agent_integrations);
        crate::session::update_config(|config| {
            config.plugins.insert(
                plugin_id.to_string(),
                PluginConfig {
                    dev: reserved,
                    source: reserved.then(|| "local".to_owned()),
                    grant: Some(CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
                        env_policy,
                        run_files: Default::default(),
                        takeover_policy,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..PluginConfig::default()
                },
            );
        })
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn a_launch_only_declaration_keeps_the_fallback_identity_without_a_detector() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("default");
        let manifest = r#"
id = "aoe.omp"
name = "OMP"
version = "2.0.0"
api_version = 21
[[agent_integrations]]
tool = "omp"
command = "omp-next"
[agent_integrations.launch]
oneshot_flag = "-p"
"#;
        let dir = super::super::plugins_dir().unwrap().join("aoe.omp");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "aoe.omp".into(),
                crate::session::PluginConfig {
                    dev: true,
                    source: Some("local".into()),
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        super::super::reload_registry();

        // The declaration owns new launches, so the listing drops the fallback.
        assert!(crate::agents::get_agent("omp").is_none());
        let session = crate::session::config::SessionConfig::default();
        // A session stored with the fallback's own command keeps its native
        // identity, which admission, mounts, resume and purge all resolve.
        let agent = crate::session::Instance::execution_agent_for("omp", "omp", &session)
            .expect("a stored fallback command keeps its native identity");
        assert_eq!(agent.name, "omp");
        assert_eq!(
            crate::session::config::container_config::resolve_active_agent(
                "omp",
                Some("omp"),
                &session
            )
            .map(|agent| agent.name),
            Some("omp"),
            "purge and mounts must still resolve the stored fallback"
        );
        let roots = crate::session::config::container_config::sandbox_content_roots(
            "omp",
            Some("omp"),
            &session,
            temp.path(),
            "11111111-2222-3333-4444-555555555555",
        )
        .unwrap();
        assert!(
            !roots.is_empty(),
            "a fresh sandbox must still own its native content roots"
        );
        // The fallback has no pane detector once OMP's adapter is gone: a running
        // screen without a plugin's declared rules reads the default Idle.
        assert_eq!(
            crate::tmux::detect_status_from_content_in(
                "",
                "⠋ Working… ⟦esc⟧\n╭── π ─╮\n╰─ ─╯",
                "omp"
            ),
            crate::session::Status::Idle
        );
        assert!(!crate::tmux::has_pane_detector("", "omp"));
    }

    #[test]
    #[serial_test::serial]
    fn always_yolo_does_not_persist_after_declaration_update() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let dir = super::super::plugins_dir().unwrap().join("acme.yolo");
        std::fs::create_dir_all(&dir).unwrap();
        let mut instance = Instance::new("yolo", temp.path().to_str().unwrap());
        instance.tool = "yolo-helper".into();
        instance.command = "yolo-helper".into();

        for (declaration, expected) in [
            ("kind = \"always\"", true),
            ("kind = \"flag\"\nflag = \"--yes\"", false),
        ] {
            let manifest = format!(
                "id = \"acme.yolo\"\nname = \"Yolo\"\nversion = \"1.0.0\"\napi_version = 21\n[[agent_integrations]]\ntool = \"yolo-helper\"\ncommand = \"yolo-helper\"\n[agent_integrations.launch.yolo]\n{declaration}\n"
            );
            std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
            crate::session::update_config(|config| {
                config.plugins.insert(
                    "acme.yolo".into(),
                    crate::session::PluginConfig {
                        grant: Some(crate::session::CapabilityGrant {
                            manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                                manifest.as_bytes(),
                            ),
                            capabilities: Vec::new(),
                            env_policy: None,
                            run_files: Default::default(),
                            takeover_policy: None,
                            adapter_digests: Default::default(),
                            granted_at: crate::time::Timestamp::now(),
                        }),
                        ..Default::default()
                    },
                );
            })
            .unwrap();
            super::super::reload_registry();
            assert_eq!(instance.is_yolo_mode(), expected);
            assert!(!instance.yolo_mode);
        }
    }

    #[test]
    #[serial_test::serial]
    fn declaration_identity_is_bound_to_its_registry_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.identity", "identity-helper");
        let registry = super::super::reload_registry();
        let original = declared_agent(registry, "identity-helper", std::iter::empty()).unwrap();
        original
            .with_definition(|agent| {
                assert_eq!(agent.name, "identity-helper");
                assert_eq!(agent.binary, "identity-helper");
                assert_eq!((agent.detect_status)(""), crate::session::Status::Unknown);
            })
            .unwrap();
        crate::session::update_config(|config| {
            config.plugins.get_mut("acme.identity").unwrap().enabled = false;
        })
        .unwrap();
        let disabled = super::super::reload_registry();
        assert!(declared_agent(disabled, "identity-helper", std::iter::empty()).is_none());
        assert_eq!(
            original.contribution().command.as_deref(),
            Some("identity-helper")
        );
        assert!(original.while_current(|| ()).is_none());
        assert!(agent_command("identity-helper", std::iter::empty()).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn omp_fallback_remains_available_without_an_active_status_provider() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let mut instance = Instance::new("omp-fallback", temp.path().to_str().unwrap());
        instance.tool = "omp".into();
        instance.status = crate::session::Status::Running;

        let assert_fallback = || {
            assert_eq!(instance.get_tool_command(), "omp");
            assert_eq!(owned_status(&instance, false), None);
            let agent = instance.status_agent().expect("built-in OMP");
            assert_eq!(
                (agent.detect_status)("plain command output"),
                crate::session::Status::Idle
            );
            assert_eq!(
                agent.session_support.unwrap().capture.unwrap().backend,
                crate::agents::SessionCaptureBackend::Omp
            );
        };

        super::super::reload_registry();
        assert_fallback();
        install_test_integration("acme.omp-owner", "omp");
        super::super::reload_registry();
        assert_eq!(instance.get_tool_command(), "omp");
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );
        crate::session::update_config(|config| {
            config.plugins.get_mut("acme.omp-owner").unwrap().enabled = false;
        })
        .unwrap();
        super::super::reload_registry();
        assert_fallback();
    }

    #[test]
    #[serial_test::serial]
    fn approved_omp_declaration_supersedes_bundled_contract_and_revocation_restores_it() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let manifest = r#"
id = "aoe.omp-owner"
name = "OMP integration"
version = "1.0.0"
api_version = 21
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "omp"
command = "OMP_MODE=plugin omp-next --verbose"
provider_versions = ["^18"]
replies = true
[agent_integrations.launch]
oneshot_flag = "--print"
model_flag = "--model"
container_env = { PI_CODING_AGENT_DIR = "/root/plugin-omp" }
[agent_integrations.launch.yolo]
kind = "flag"
flag = "--plugin-auto"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"
[agent_integrations.detection]
mode = "native_only"
"#;
        let dir = super::super::plugins_dir().unwrap().join("aoe.omp-owner");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        let mut instance = Instance::new("omp-declaration", temp.path().to_str().unwrap());
        instance.tool = "omp".into();
        instance.status = crate::session::Status::Running;
        assert!(
            instance.command.is_empty(),
            "legacy rows have no stored command"
        );
        let fallback = || {
            let agent = crate::agents::get_agent("omp").expect("bundled fallback");
            assert_eq!(agent.oneshot_flag, Some("-p"));
            assert_eq!(
                agent.container_env,
                &[("PI_CODING_AGENT_DIR", "/root/.omp/agent")]
            );
            assert_eq!(
                (agent.detect_status)("plain command output"),
                crate::session::Status::Idle
            );
            assert!(agent.session_support.unwrap().capture.is_some());
            assert_eq!(instance.get_tool_command(), "omp");
            assert!(instance.declared_agent().is_none());
        };
        super::super::reload_registry();
        fallback(); // Present but not approved.
        crate::session::update_config(|config| {
            config.plugins.insert(
                "aoe.omp-owner".into(),
                crate::session::PluginConfig {
                    dev: true,
                    source: Some("local".into()),
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: vec!["session.integration".into()],
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        super::super::reload_registry();
        assert!(crate::agents::get_agent("omp").is_none());
        assert_eq!(
            instance.get_tool_command(),
            "OMP_MODE=plugin omp-next --verbose"
        );
        assert_eq!(
            instance.launch_executable_token().as_deref(),
            Some("omp-next")
        );
        assert!(instance.supports_native_resume());
        let declared = instance.declared_agent().expect("approved declaration");
        declared.with_definition(|agent| {
            assert!(instance.launch_invokes_resolved_agent_directly(agent));
            assert_eq!(agent.oneshot_flag, Some("--print"));
            assert_eq!(agent.container_env, &[("PI_CODING_AGENT_DIR", "/root/plugin-omp")]);
            assert!(matches!(agent.yolo.as_ref(), Some(crate::agents::YoloMode::CliFlag(flag)) if *flag == "--plugin-auto"));
            assert!(matches!(agent.session_support.unwrap().resume, crate::agents::ResumeStrategy::Flag("--continue")));
            assert_eq!(agent.session_support.unwrap().capture.unwrap().sandbox, crate::agents::SessionCaptureContext::Unsupported);
        }).unwrap();
        let mut selecting = instance.clone();
        selecting.extra_args = "--continue".into();
        assert_eq!(
            selecting.command_session_selector().as_deref(),
            Some("--continue"),
            "the declaration's resume flag decides, as at launch"
        );
        assert!(replies_configured(&instance));
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );
        crate::session::update_config(|config| {
            config.plugins.get_mut("aoe.omp-owner").unwrap().enabled = false;
        })
        .unwrap();
        super::super::reload_registry();
        assert!(declared.while_current(|| ()).is_none());
        fallback();
        crate::session::update_config(|config| {
            let plugin = config.plugins.get_mut("aoe.omp-owner").unwrap();
            plugin.enabled = true;
            plugin.grant = None;
        })
        .unwrap();
        super::super::reload_registry();
        fallback(); // Revoked approval must not authorize the declaration.
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn status_prefers_own_provider_then_detection_alias() {
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("alias-ownership");
        let mut config = crate::session::Config::default();
        config
            .session
            .agent_detect_as
            .insert("own-agent".into(), "alias-agent".into());
        config
            .session
            .agent_detect_as
            .insert("unclaimed-agent".into(), "alias-agent".into());
        crate::tmux::status_rules::install_from_config("alias-ownership", &config);
        install_test_integration("acme.alias", "alias-agent");
        super::super::reload_registry();

        let mut instance = Instance::new("alias-report", "/tmp");
        instance.tool = "own-agent".into();
        instance.source_profile = "alias-ownership".into();
        instance.status = crate::session::Status::Running;
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );
        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let mut report = snapshot();
        report.instance_id = instance.id.clone();
        dir_guard::write_atomic(
            dir.as_fd(),
            "integration-acme.alias.json",
            &serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Waiting, true))
        );

        install_test_integration("acme.own", "own-agent");
        super::super::reload_registry();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );
        report.status = AgentIntegrationStatus::Running;
        dir_guard::write_atomic(
            dir.as_fd(),
            "integration-acme.own.json",
            &serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Running, true))
        );
        install_test_integration("acme.duplicate", "own-agent");
        super::super::reload_registry();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );

        // Two claims on the detection alias leave a session whose own name no
        // plugin claims owned but unreadable.
        install_test_integration("acme.alias-two", "alias-agent");
        super::super::reload_registry();
        let mut wrapper = Instance::new("alias-ambiguity", "/tmp");
        wrapper.tool = "unclaimed-agent".into();
        wrapper.source_profile = "alias-ownership".into();
        assert_eq!(
            owned_status(&wrapper, false),
            Some((crate::session::Status::Unknown, false))
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn configured_custom_agent_name_owns_no_plugin_status() {
        // The report lives under the hook base, so isolate it before the temp HOME.
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("custom-shadow");
        install_test_integration("acme.shadow-provider", "shadow-agent");
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("shadow-agent".into(), "/opt/custom/shadow --serve".into());
        })
        .unwrap();
        let registry = super::super::reload_registry();

        let mut instance = Instance::new("custom-shadow", "/tmp");
        instance.tool = "shadow-agent".into();
        instance.source_profile = "custom-shadow".into();
        instance.status = crate::session::Status::Running;
        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let mut report = snapshot();
        report.instance_id = instance.id.clone();
        dir_guard::write_atomic(
            dir.as_fd(),
            "integration-acme.shadow-provider.json",
            &serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();

        // The custom wrapper owns its own program, so the plugin claims neither
        // its status nor its replies even with a matching report present.
        assert!(!configured(&instance));
        assert!(!replies_configured(&instance));
        assert_eq!(owned_status(&instance, false), None);
        assert!(declared_agent(registry, "shadow-agent", std::iter::empty()).is_none());
    }

    /// The declared pause belongs to the program the declaration owns, so a
    /// custom wrapper, an override or another stored command keeps the built-in
    /// table's pace for its tool instead of inheriting that delay.
    #[test]
    #[serial_test::serial]
    fn a_declared_enter_delay_paces_only_the_program_it_declares() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_paced_test_integration("acme.paced-provider", "pacer-helper", 150);
        super::super::reload_registry();

        let instance = |tool: &str, command: &str| {
            let mut instance = Instance::new("paced-delay", temp.path().to_str().unwrap());
            instance.tool = tool.into();
            instance.command = command.into();
            instance
        };

        // The declared program takes the declared pause.
        assert_eq!(instance("pacer-helper", "").send_keys_enter_delay(), 150);

        // A stored command that is not the declared one is another program.
        assert_eq!(
            instance("pacer-helper", "/opt/other/paced --serve").send_keys_enter_delay(),
            0
        );

        // A command override replaces the declared program.
        crate::session::update_config(|config| {
            config
                .session
                .agent_command_override
                .insert("pacer-helper".into(), "/opt/override/paced --serve".into());
        })
        .unwrap();
        assert_eq!(instance("pacer-helper", "").send_keys_enter_delay(), 0);

        // So does a custom agent of the same name.
        crate::session::update_config(|config| {
            config.session.agent_command_override.remove("pacer-helper");
            config
                .session
                .custom_agents
                .insert("pacer-helper".into(), "/opt/custom/paced --serve".into());
        })
        .unwrap();
        assert_eq!(instance("pacer-helper", "").send_keys_enter_delay(), 0);

        // A built-in keeps the table's pace and gains nothing from the plugin.
        assert_eq!(instance("codex", "").send_keys_enter_delay(), 150);
    }

    /// A declared marker list is what makes a plugin agent's pane typeable: it
    /// resolves through the definition instead of the built-in table, which has
    /// no entry for a plugin tool, and an empty list keeps the refusal.
    #[test]
    #[serial_test::serial]
    fn a_declared_ready_marker_gates_prompt_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_manifest(
            "acme.marker",
            r#"
id = "acme.marker"
name = "Marker"
version = "1.0.0"
api_version = 36

[[agent_integrations]]
tool = "marker-helper"
command = "marker-helper"

[agent_integrations.launch]
ready_markers = ["Ask anything", "type a message"]
blocked_markers = ["Reached the concurrent session limit"]
"#,
        );
        install_test_manifest(
            "acme.markerless",
            r#"
id = "acme.markerless"
name = "Markerless"
version = "1.0.0"
api_version = 31

[[agent_integrations]]
tool = "markerless-helper"
command = "markerless-helper"

[agent_integrations.launch]
oneshot_flag = "-p"
"#,
        );
        super::super::reload_registry();

        let instance = |tool: &str| {
            let mut instance = Instance::new("declared-markers", temp.path().to_str().unwrap());
            instance.tool = tool.into();
            instance
        };

        // The declaration reaches the definition, and the host compares it
        // against a lowercased screen like a built-in agent's markers.
        assert_eq!(
            declared_agent(
                super::super::registry(),
                "marker-helper",
                std::iter::empty()
            )
            .expect("declared")
            .with_definition(|definition| {
                definition
                    .ready_markers
                    .iter()
                    .map(|marker| marker.to_string())
                    .collect::<Vec<_>>()
            }),
            Some(vec![
                "Ask anything".to_string(),
                "type a message".to_string()
            ])
        );
        assert_eq!(
            instance("marker-helper").ready_markers(),
            ["ask anything", "type a message"]
        );

        // The blocked list is resolved the same way and lowercased too, so the
        // host can match it against a capture and refuse a prompt the ready
        // markers would have let through.
        assert_eq!(
            instance("marker-helper").blocked_markers(),
            ["reached the concurrent session limit"]
        );

        // A declaration with no markers cannot tell its input box from a dialog,
        // and declares nothing that blocks input either.
        assert!(instance("markerless-helper").ready_markers().is_empty());
        assert!(instance("markerless-helper").blocked_markers().is_empty());

        // A built-in keeps the compiled-in table and gains nothing from a plugin.
        assert_eq!(
            instance("claude").ready_markers(),
            crate::agents::ready_markers("claude")
        );
        // Its dialogs stay in the host's own blocker rules, not in a manifest.
        assert!(instance("claude").blocked_markers().is_empty());

        // The `aoe add --prompt` gate answers the same way before any row exists.
        let declared = |tool: &str| {
            declared_launch(tool, std::iter::empty())
                .map(|(command, markers)| (command, !markers.is_empty()))
        };
        assert_eq!(
            declared("marker-helper"),
            Some(("marker-helper".to_string(), true))
        );
        assert_eq!(
            declared("markerless-helper"),
            Some(("markerless-helper".to_string(), false))
        );
        assert_eq!(declared("claude"), None);
        // A configured custom agent of the same name claims the launch.
        assert_eq!(declared_launch("marker-helper", ["marker-helper"]), None);

        // A launch stores the declaration's command, so the delivery guard has
        // to read that as the agent's own program; a wrapper still loses it.
        let mut launched = instance("marker-helper");
        launched.command = "marker-helper".into();
        assert!(launched.launches_agent_itself());
        let mut wrapped = instance("marker-helper");
        wrapped.command = "wrapper.sh".into();
        assert!(!wrapped.launches_agent_itself());

        // Disabling the plugin leaves the tool unknown, not a stale declaration:
        // the refusal returns instead of markers nobody grants any more.
        crate::session::update_config(|config| {
            config.plugins.get_mut("acme.marker").unwrap().enabled = false;
        })
        .unwrap();
        super::super::reload_registry();
        assert_eq!(declared_launch("marker-helper", std::iter::empty()), None);
        assert!(instance("marker-helper").ready_markers().is_empty());
        assert!(instance("marker-helper").blocked_markers().is_empty());
    }

    /// A reply dialog can open while the plugin owns the name. Adding a custom
    /// command for that tool withdraws the authority the dialog was opened
    /// under, so the sink must refuse instead of sending keys to the custom
    /// program's pane.
    #[test]
    #[serial_test::serial(hook_base)]
    fn respond_refuses_after_a_custom_program_takes_the_name() {
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.stale-reply", "reply-agent");
        super::super::reload_registry();

        let mut instance = Instance::new("stale-reply-test", "/tmp");
        instance.tool = "reply-agent".into();
        instance.status = crate::session::Status::Running;
        assert_eq!(
            custom_ownership(&instance, "reply-agent"),
            CustomOwnership::Plugin
        );

        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("reply-agent".into(), "/opt/custom/reply --serve".into());
        })
        .unwrap();
        let mut retained = snapshot();
        retained.instance_id = instance.id.clone();
        let error = respond(
            &instance,
            &retained,
            AgentIntegrationResponse::Approval {
                choice: IntegrationApprovalChoice::Allow,
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("does not own its replies"),
            "the reply must be refused on ownership, got {error}"
        );
        assert!(
            error
                .to_string()
                .contains("a custom program now runs this agent"),
            "the refusal must name the custom program, got {error}"
        );

        // An unreadable configuration is not evidence of a custom program, and
        // the refusal must say so rather than claim one runs the agent.
        use std::os::unix::fs::PermissionsExt as _;
        struct Restore<'a> {
            path: &'a std::path::Path,
            mode: u32,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ =
                    std::fs::set_permissions(self.path, std::fs::Permissions::from_mode(self.mode));
            }
        }
        let config = crate::session::config::config_path().unwrap();
        let mode = std::fs::metadata(&config).unwrap().permissions().mode();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore {
            path: &config,
            mode,
        };
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let unreadable = respond(
            &instance,
            &retained,
            AgentIntegrationResponse::Approval {
                choice: IntegrationApprovalChoice::Allow,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            unreadable.contains("the configuration is unreadable")
                && unreadable.contains("does not own its replies"),
            "a config that cannot be read must not be called a custom program, got {unreadable}"
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn a_declaration_with_pane_rules_keeps_the_pane_while_no_report_arrives() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_pane_rule_test_integration("acme.pane-fallback", "helper");
        super::super::reload_registry();

        let mut instance = Instance::new("pane-fallback", "/tmp");
        instance.tool = "helper".into();
        instance.status = crate::session::Status::Running;
        assert_eq!(
            owned_status(&instance, false),
            None,
            "no report, so the declared rules decide instead of an owned Unknown"
        );
        let plan =
            crate::tmux::DetectionPlan::for_manifest(&instance.source_profile, "helper", "helper")
                .expect("the declaration gives its agent a detector");
        assert_eq!(
            plan.detect("working (3s)", &crate::tmux::Observation::new("", None))
                .status,
            Some(crate::session::Status::Running)
        );
    }

    /// The declaration has no pane rules, so only the sandbox fallback can hand the
    /// status back to the pane here (#5406).
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_sandboxed_session_shows_its_launch_report_and_otherwise_keeps_the_pane() {
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.sandboxed", "helper");
        super::super::reload_registry();

        let mut instance = Instance::new("sandboxed-status", "/tmp");
        instance.tool = "helper".into();
        instance.status = crate::session::Status::Running;
        instance.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
        instance.sandbox_launch = Some(crate::session::test_support::sandbox_launch_record(
            temp.path(),
            "launch-a",
        ));
        assert_eq!(owned_status(&instance, false), None, "no report yet");

        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let mut report = snapshot();
        report.instance_id = instance.id.clone();
        // A container pid names no host process.
        report.writer_pid = i32::MAX as u32;
        for (launch, expected) in [
            ("launch-a", Some((crate::session::Status::Waiting, true))),
            ("launch-b", None),
        ] {
            report.launch_id = Some(launch.into());
            dir_guard::write_atomic(
                dir.as_fd(),
                "integration-acme.sandboxed.json",
                &serde_json::to_vec(&report).unwrap(),
            )
            .unwrap();
            assert_eq!(owned_status(&instance, false), expected, "{launch}");
        }
    }

    /// A dead pane outranks a declared fallback, as it does every other signal:
    /// the last screen can still show a status the ended pane cannot mean.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_dead_pane_outranks_the_declared_rules() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_pane_rule_test_integration("acme.pane-dead", "helper");
        super::super::reload_registry();

        let mut instance = Instance::new("pane-dead", "/tmp");
        instance.tool = "helper".into();
        instance.status = crate::session::Status::Running;
        assert_eq!(
            owned_status(&instance, true),
            Some((crate::session::Status::Error, false)),
            "a dead pane reads Error instead of falling back to its last screen"
        );
        // The sandbox branch has the same gate, so a sandboxed Session with no
        // report does not reach its pane either.
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert_eq!(
            owned_status(&instance, true),
            Some((crate::session::Status::Error, false)),
            "a sandboxed Session with a dead pane reads Error, not the sandbox pane fallback"
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn a_plugin_whose_hooks_set_status_shows_its_own_idle_and_unknown() {
        use crate::session::Status;

        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let tool = |name: &str, event: &str, field: &str| {
            format!(
                r#"
[[agent_integrations]]
tool = "{name}"
command = "{name}"

[agent_integrations.hooks]
settings_rel_path = ".{name}/hooks/aoe.json"
format = "json_settings"

[[agent_integrations.hooks.events]]
event = "{event}"
{field}
"#
            )
        };
        let manifest = format!(
            r#"id = "acme.hooks-only"
name = "Hooks only"
version = "0.1.0"
api_version = 36
{}{}{}{}{}"#,
            tool("hook-status", "UserPromptSubmit", "status = \"running\""),
            tool("hook-idle-only", "Stop", "status = \"idle\""),
            tool(
                "hook-identity",
                "SessionStart",
                "identity_field = \"session_id\""
            ),
            tool("hook-custom", "UserPromptSubmit", "status = \"running\""),
            tool("hook-override", "UserPromptSubmit", "status = \"running\""),
        );
        install_test_manifest("acme.hooks-only", &manifest);
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("hook-custom".into(), "hook-custom".into());
            config
                .session
                .agent_command_override
                .insert("hook-override".into(), "hook-override".into());
        })
        .unwrap();
        super::super::reload_registry();

        let shown = |tool: &str, view: crate::session::View, status: Status| {
            let mut inst = Instance::new("hooks-shown-status", "/tmp");
            inst.tool = tool.into();
            inst.command = tool.into();
            inst.view = view;
            inst.status = status;
            inst.shown_status()
        };
        use crate::session::View::{Structured, Terminal};
        let cases = [
            ("hook-status", Terminal, Status::Idle, Status::Idle),
            ("hook-status", Terminal, Status::Unknown, Status::Unknown),
            ("hook-status", Structured, Status::Unknown, Status::Running),
            ("hook-idle-only", Terminal, Status::Idle, Status::Running),
            ("hook-identity", Terminal, Status::Idle, Status::Running),
            ("hook-custom", Terminal, Status::Idle, Status::Running),
            ("hook-override", Terminal, Status::Idle, Status::Running),
        ];
        for (tool, view, status, want) in cases {
            assert_eq!(
                shown(tool, view, status),
                want,
                "{tool} {view:?} {status:?}"
            );
        }

        crate::session::update_config(|config| config.session.agent_hooks = false).unwrap();
        assert_eq!(
            shown("hook-status", Terminal, Status::Idle),
            Status::Running,
            "agent hooks off"
        );

        std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();
        assert_eq!(
            shown("hook-status", Terminal, Status::Idle),
            Status::Running,
            "unreadable config"
        );
    }

    #[test]
    #[serial_test::serial]
    fn provider_rejects_duplicate_active_claims() {
        let temp = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.integration-one", "shared-agent");
        install_test_integration("acme.integration-two", "shared-agent");

        let registry = super::super::PluginRegistry::load(&crate::session::Config::load_or_warn());
        let error = match provider(&registry, "shared-agent") {
            Err(error) => error,
            Ok(_) => panic!("duplicate integration claims must be rejected"),
        };
        assert!(error.to_string().contains("multiple approved integrations"));
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn unsupported_provider_version_leaves_the_session_to_pane_rules() {
        let (_base, _base_path, _hook_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.integration-version", "version-agent");
        super::super::reload_registry();

        let mut instance = Instance::new("integration-version-test", "/tmp");
        instance.tool = "version-agent".into();
        instance.status = crate::session::Status::Running;
        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let leaf = "integration-acme.integration-version.json";

        let mut report = snapshot();
        report.instance_id = instance.id.clone();
        report.provider_version = "19.0.0".into();
        dir_guard::write_atomic(dir.as_fd(), leaf, &serde_json::to_vec(&report).unwrap()).unwrap();
        assert_eq!(
            owned_status(&instance, false),
            None,
            "an unsupported provider must keep pane detection instead of reading as an owned Unknown"
        );
        assert!(
            super::snapshot(&instance).is_none(),
            "no reply dialog may open for a provider version the declaration does not describe"
        );
        let error = respond(
            &instance,
            &report,
            AgentIntegrationResponse::Approval {
                choice: IntegrationApprovalChoice::Allow,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("19.0.0") && error.contains("provider_versions"),
            "a reply on an unlisted provider version must name the version and the declaration: {error}"
        ); // The provider wrote the version string: an escape sequence in it must
           // not reach the status line as a terminal control.
        report.provider_version = "19.0.0\u{1b}[2J".into();
        dir_guard::write_atomic(dir.as_fd(), leaf, &serde_json::to_vec(&report).unwrap()).unwrap();
        let escaped = respond(
            &instance,
            &report,
            AgentIntegrationResponse::Approval {
                choice: IntegrationApprovalChoice::Allow,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            escaped.contains("\\u{1b}") && !escaped.contains('\u{1b}'),
            "a provider-written version must reach the error escaped: {escaped:?}"
        );

        // A stale report from an exited writer is not evidence about the
        // running provider, so it stays an owned Unknown.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let exited = child.id();
        child.wait().unwrap();
        report.provider_version = "19.0.0".into();
        report.writer_pid = exited;
        dir_guard::write_atomic(dir.as_fd(), leaf, &serde_json::to_vec(&report).unwrap()).unwrap();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false)),
            "an incompatible report from an exited writer must not hand the session to pane rules"
        );

        report.provider_version = "18.11.1".into();
        report.writer_pid = std::process::id();
        dir_guard::write_atomic(dir.as_fd(), leaf, &serde_json::to_vec(&report).unwrap()).unwrap();

        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Waiting, true)),
            "a supported provider keeps its report"
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn respond_writes_private_reply_and_delivers_declared_wake_key() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let (_base, _base_path, _hook_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.integration-reply", "reply-agent");
        let registry = super::super::reload_registry();

        let mut instance = Instance::new("integration-reply-test", "/tmp");
        instance.tool = "reply-agent".into();
        instance.status = crate::session::Status::Running;
        let tmux = crate::tmux::Session::new(&instance.id, &instance.title).unwrap();
        tmux.create("/tmp", Some("od -An -tx1"), "default").unwrap();
        struct KillSession(crate::tmux::Session);
        impl Drop for KillSession {
            fn drop(&mut self) {
                let _ = self.0.kill();
            }
        }
        let _kill = KillSession(crate::tmux::Session::from_name(tmux.name()));

        let mut current = snapshot();
        current.instance_id = instance.id.clone();
        current.provider_version = "18.11.1".into();
        current.reply_keys = vec!["F12".into()];
        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let report_name = "integration-acme.integration-reply.json";
        dir_guard::write_atomic(
            dir.as_fd(),
            report_name,
            &serde_json::to_vec(&current).unwrap(),
        )
        .unwrap();

        let response = AgentIntegrationResponse::Approval {
            choice: IntegrationApprovalChoice::Allow,
        };
        respond(&instance, &current, response.clone()).unwrap();

        let reply_path = _hook_tmp
            .path()
            .join("aoe-hooks")
            .join(&instance.id)
            .join("integration-acme.integration-reply.reply.json");
        let reply_meta = std::fs::metadata(&reply_path).unwrap();
        assert_eq!(reply_meta.mode() & 0o7777, 0o600);
        let reply: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
        assert_eq!(reply["prompt_id"], "approval");
        assert_eq!(reply["instance_id"], instance.id);
        assert_eq!(reply["response"]["choice"], "allow");
        assert_eq!(
            reply["nonce"],
            prompt_nonce(&current, current.prompt.as_ref().unwrap())
        );

        let mut pane = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            pane = tmux.capture_pane(20).unwrap();
            if pane.contains("^[[24~") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            pane.contains("^[[24~"),
            "provider-declared F12 must be delivered to the pane, got {pane:?}"
        );

        // tmux would send the wake key to every pane, so it is refused; the answer stays.
        assert!(crate::tmux::tmux_command()
            .args([
                "set-window-option",
                "-t",
                tmux.name(),
                "synchronize-panes",
                "on"
            ])
            .status()
            .unwrap()
            .success());
        std::fs::remove_file(&reply_path).unwrap();
        let error = respond(&instance, &current, response).unwrap_err();
        assert!(error.is::<ReplyNotWoken>(), "{error:#}");
        assert!(reply_path.exists());
        drop(registry);
    }

    #[test]
    fn a_prompt_nonce_names_one_prompt_and_is_url_safe() {
        let snapshot = AgentIntegrationSnapshot {
            schema_version: 1,
            instance_id: "s-1".into(),
            provider_version: "1.0.0".into(),
            provider_session_id: "p-1".into(),
            writer_pid: 42,
            launch_id: None,
            revision: 3,
            status: AgentIntegrationStatus::Waiting,
            reply_keys: vec!["F12".into()],
            prompt: None,
        };
        let prompt =
            |id: &str| aoe_plugin_api::agent_integration::AgentIntegrationPrompt::Approval {
                id: id.into(),
                title: "Run?".into(),
                allow_always: false,
            };
        // A provider writes the prompt id, so it may hold anything: the nonce
        // puts it in a URL path, so it must be stable and path-safe.
        let nonce = prompt_nonce(&snapshot, &prompt("a/b c\u{1b}"));
        assert!(nonce.starts_with(PANE_NONCE_PREFIX));
        assert!(nonce.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert_eq!(nonce, prompt_nonce(&snapshot, &prompt("a/b c\u{1b}")));
        assert_ne!(nonce, prompt_nonce(&snapshot, &prompt("other")));
        let mut later = snapshot.clone();
        later.revision += 1;
        assert_ne!(
            nonce,
            prompt_nonce(&later, &prompt("a/b c\u{1b}")),
            "a new revision is a new prompt"
        );
        let mut other_keys = snapshot.clone();
        other_keys.reply_keys = vec!["F11".into()];
        assert_ne!(
            nonce,
            prompt_nonce(&other_keys, &prompt("a/b c\u{1b}")),
            "the wake keys are part of what an answer names"
        );
        // The rest of what `same_prompt` compares, so an answer cannot outlive a
        // provider upgrade, a replacement launch or a changed approval.
        let cases = [
            ({
                let mut other = snapshot.clone();
                other.provider_version = "1.0.1".into();
                other
            }),
            ({
                let mut other = snapshot.clone();
                other.launch_id = Some("launch-2".into());
                other
            }),
            ({
                let mut other = snapshot.clone();
                other.provider_session_id = "p-2".into();
                other
            }),
            ({
                let mut other = snapshot.clone();
                other.writer_pid += 1;
                other
            }),
        ];
        for other in cases {
            assert_ne!(
                nonce,
                prompt_nonce(&other, &prompt("a/b c\u{1b}")),
                "{other:?}"
            );
        }
        let retitled = aoe_plugin_api::agent_integration::AgentIntegrationPrompt::Approval {
            id: "a/b c\u{1b}".into(),
            title: "Run something else?".into(),
            allow_always: false,
        };
        assert_ne!(
            nonce,
            prompt_nonce(&snapshot, &retitled),
            "the approval the user saw is part of what an answer names"
        );
    }

    use aoe_plugin_api::agent_integration::{
        AgentIntegrationAnswer, AgentIntegrationOption, AgentIntegrationQuestion,
    };

    #[test]
    fn validates_prompt_identity_and_answer_payloads() {
        let prompt = AgentIntegrationPrompt::Question {
            id: "ask".into(),
            title: "Pick".into(),
            questions: vec![AgentIntegrationQuestion {
                id: "db".into(),
                question: "Database?".into(),
                multi: false,
                recommended: None,
                options: vec![AgentIntegrationOption {
                    label: "SQLite".into(),
                    description: None,
                }],
            }],
        };
        let answer = |id: &str, label: &str| AgentIntegrationResponse::Question {
            answers: vec![AgentIntegrationAnswer {
                id: id.into(),
                selected_options: vec![label.into()],
                custom_input: None,
            }],
        };
        assert!(validate_response(&prompt, &answer("db", "SQLite")).is_ok());
        assert!(validate_response(&prompt, &answer("wrong", "SQLite")).is_err());
        assert!(validate_response(&prompt, &answer("db", "unknown")).is_err());
    }
    fn snapshot() -> AgentIntegrationSnapshot {
        AgentIntegrationSnapshot {
            schema_version: 1,
            instance_id: "host-test".into(),
            provider_version: "18.11.1".into(),
            provider_session_id: "provider-session".into(),
            writer_pid: std::process::id(),
            launch_id: None,
            revision: 1,
            status: AgentIntegrationStatus::Waiting,
            reply_keys: vec!["F12".into()],
            prompt: Some(AgentIntegrationPrompt::Approval {
                id: "approval".into(),
                title: "Run command?".into(),
                allow_always: false,
            }),
        }
    }

    #[test]
    fn consent_lines_escape_nested_values() {
        use aoe_plugin_api::agent_integration::{AgentLaunchDeclaration, AgentReplyDeclaration};
        let integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            launch: Some(AgentLaunchDeclaration {
                install_hint: Some("install \u{202e}now".into()),
                container_env: [("TEST".into(), "x\u{1b}y".into())].into_iter().collect(),
                ..Default::default()
            }),
            reply_fallback: Some(AgentReplyDeclaration {
                allow: vec![AgentKeyDeclaration::Literal {
                    value: "\u{202e}".into(),
                }],
                allow_always: None,
                deny: vec![AgentKeyDeclaration::Named {
                    value: "Enter".into(),
                }],
            }),
            ..Default::default()
        };
        let lines = consent_lines("acme.helper", 76, &integration).join("\n");
        assert!(!lines.contains('\u{202e}') && !lines.contains('\u{1b}'));
        assert!(lines.contains("\\u{202e}") && lines.contains("\\u{1b}"));
    }

    /// The prompt lists only mounts a launch would apply: a takeover's rows
    /// that pin to the bundled fallback's.
    #[test]
    fn consent_lines_disclose_the_sandbox_mounts_a_launch_applies() {
        use aoe_plugin_api::agent_integration::{
            AcpProxy, AgentHomeSeedFile, AgentLaunchDeclaration, AgentProviderMount,
            AgentSandboxMount, HomeSeed,
        };
        let mount = |dir: &str| AgentSandboxMount {
            host_dir: dir.into(),
            container_dir: dir.into(),
            config_dir_env_var: None,
            copy_files: vec![
                "settings.json".into(),
                "a\u{1b}b".into(),
                "CLAUDE.md".into(),
            ],
            copy_dirs: vec!["skills".into()],
            preserve_files: vec!["settings.json".into()],
            native_state: vec![],
            host_process_markers: vec![],
            follow_imports_in: vec!["CLAUDE.md".into()],
            retains_native_resume: false,
            home_seed_files: vec![AgentHomeSeedFile {
                name: ".claude.json".into(),
                seed: HomeSeed::ClaudeOnboarding,
            }],
        };
        let integration = |tool: &str, dir: &str| AgentIntegrationContribution {
            tool: tool.into(),
            command: Some(format!("{tool}-next")),
            launch: Some(AgentLaunchDeclaration::default()),
            sandbox_mounts: vec![mount(dir)],
            providers: vec![AgentProvider {
                id: "cloud".into(),
                label: "Cloud".into(),
                description: None,
                env: [("USE_CLOUD".to_string(), "1".to_string())].into(),
                active_when: None,
                forward: vec!["CLOUD_REGION".into()],
                mounts: vec![AgentProviderMount {
                    host_path_env: Some("CLOUD_CREDS".into()),
                    host_path: Some(".cloud/creds.json".into()),
                    container_path: ".cloud/creds.json".into(),
                }],
            }],
            ..Default::default()
        };
        let shown = |id: &str, integration: &AgentIntegrationContribution| {
            consent_lines(id, 76, integration).join("\n")
        };

        let applied = shown("aoe.claude", &integration("claude", ".claude"));
        assert!(
            applied.contains(
                "  sandbox mount: copies ~/.claude into the sandbox at /root/.claude (refreshed each launch: a\\u{1b}b, CLAUDE.md; seeded when absent: skills; kept once present: settings.json; imports followed in: CLAUDE.md; home files: .claude.json); new stores are also seeded from the bundled claude defaults"
            ),
            "{applied}"
        );
        assert!(
            applied.contains(
                "  provider cloud (Cloud): sets USE_CLOUD=\"1\"; forwards host CLOUD_REGION into the sandbox; mounts $CLOUD_CREDS, else ~/.cloud/creds.json at /root/.cloud/creds.json (read-only; writable on a runtime that cannot enforce read-only, such as Apple Container)"
            ),
            "{applied}"
        );
        let helper = shown("acme.helper", &integration("helper", ".helper"));
        assert!(
            helper.contains("  provider cloud (Cloud): sets USE_CLOUD=\"1\""),
            "{helper}"
        );
        let acp_only = AgentIntegrationContribution {
            launch: None,
            command: None,
            acp: Some(AcpDeclaration {
                structured_fork: None,
                id: "claude".into(),
                aliases: Vec::new(),
                display_name: "claude".into(),
                proxy: AcpProxy {
                    command: "bin/proxy".into(),
                    protocol_version: 2,
                    primitive_schema_version: 4,
                },
                adapter: None,
                adapter_args: Vec::new(),
                provider_switch_model: None,
                env: Default::default(),
                compat: None,
                profile: Default::default(),
                failure_policy: AcpFailurePolicy::Refuse,
                transcript_shared_with_cli: None,
            }),
            ..integration("claude", ".claude")
        };
        for (id, integration) in [
            ("acme.claude", integration("claude", ".claude")),
            ("acme.helper", integration("helper", ".helper")),
            ("aoe.claude", integration("claude", ".elsewhere")),
            ("aoe.omp", integration("omp", ".omp")),
            ("aoe.claude", acp_only),
        ] {
            let lines = shown(id, &integration);
            assert!(!lines.contains("sandbox mount"), "{id}: {lines}");
            assert_eq!(
                lines.contains("forwards host"),
                id.starts_with("aoe."),
                "{id}: {lines}"
            );
            // Without a launch the takeover keeps the bundled providers, not its own.
            if integration.launch.is_none() {
                assert!(!lines.contains("provider cloud"), "{id}: {lines}");
                assert!(
                    lines.contains("  provider vertex (Vertex AI): "),
                    "{id}: {lines}"
                );
            }
        }
        // A takeover that omits the table discloses the fallback's secrets it inherits.
        let inherited = shown(
            "aoe.claude",
            &AgentIntegrationContribution {
                providers: Vec::new(),
                ..integration("claude", ".claude")
            },
        );
        assert!(
            inherited.contains("mounts $GOOGLE_APPLICATION_CREDENTIALS, else ~/.config/gcloud/application_default_credentials.json at /root/.config/gcloud/application_default_credentials.json (read-only; writable on a runtime that cannot enforce read-only, such as Apple Container)"),
            "{inherited}"
        );
    }

    /// A launch applies `launch.env`, so the prompt has to show that map.
    #[test]
    fn consent_lines_disclose_the_launch_environment() {
        use aoe_plugin_api::agent_integration::AgentLaunchDeclaration;
        let mut integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            launch: Some(AgentLaunchDeclaration::default()),
            ..Default::default()
        };
        let without = consent_lines("acme.helper", 76, &integration).join("\n");
        assert!(!without.contains("launch environment"), "{without}");

        integration.launch.as_mut().unwrap().env = [
            ("EXAMPLE_ID".to_string(), "{instance_id}\u{1b}".to_string()),
            ("EXAMPLE_STATE".to_string(), "{home}/.example".to_string()),
        ]
        .into_iter()
        .collect();
        let lines = consent_lines("acme.helper", 76, &integration).join("\n");
        assert!(
            lines.contains(
                "  launch environment: EXAMPLE_ID=\"{instance_id}\\u{1b}\", EXAMPLE_STATE=\"{home}/.example\""
            ),
            "{lines}"
        );

        // Quoting is what keeps the entry boundaries readable: unquoted, this
        // one entry renders exactly as two would.
        integration.launch.as_mut().unwrap().env =
            [("FIRST".to_string(), "one, SECOND=two".to_string())]
                .into_iter()
                .collect();
        let lines = consent_lines("acme.helper", 76, &integration).join("\n");
        assert!(
            lines.contains(r#"  launch environment: FIRST="one, SECOND=two""#),
            "{lines}"
        );

        // A quote or backslash in the value is escaped, or it would end the
        // quoting early and restore the same ambiguity.
        integration.launch.as_mut().unwrap().env =
            [("FIRST".to_string(), "a\", SECOND=\"b".to_string())]
                .into_iter()
                .collect();
        let lines = consent_lines("acme.helper", 76, &integration).join("\n");
        assert!(
            lines.contains(r#"  launch environment: FIRST="a\", SECOND=\"b""#),
            "{lines}"
        );
    }

    #[test]
    fn consent_lines_disclose_and_escape_the_acp_declaration() {
        use aoe_plugin_api::agent_integration::{
            AcpAdapter, AcpCompat, AcpEnv, AcpMode, AcpProfile, AcpProxy,
        };
        let integration = AgentIntegrationContribution {
            tool: "helper".into(),
            acp: Some(AcpDeclaration {
                structured_fork: None,
                id: "helper-acp".into(),
                aliases: vec!["helper-cli".into()],
                display_name: "Helper\u{202e}".into(),
                proxy: AcpProxy {
                    command: "bin/pro\u{1b}xy".into(),
                    protocol_version: 2,
                    primitive_schema_version: 4,
                },
                adapter: Some(AcpAdapter {
                    upstream_package: "@acme/helper-acp".into(),
                    upstream_pin: "2.1.0".into(),
                    package_dir: "adapter".into(),
                    binary: None,
                    agent_cli: None,
                }),
                adapter_args: vec!["--stdio".into(), "a\u{1b}b".into(), "c d".into()],
                provider_switch_model: Some("auto\u{1b}".into()),
                env: AcpEnv {
                    allowlist: vec!["HELPER_KEY".into(), "HELPER_HOME".into()],
                    host_only: vec!["HELPER_HOME".into()],
                    defaults: [("HELPER_REGION".to_string(), "eu".to_string())].into(),
                },
                compat: Some(AcpCompat {
                    expected_agent_name: Some("@acme/helper-acp".into()),
                    min_version: Some("2.0.0".into()),
                    capability_min_versions: [("steering".to_string(), "2.1.0".to_string())].into(),
                }),
                profile: AcpProfile {
                    modes: vec![AcpMode {
                        id: "auto".into(),
                        approval_class: aoe_plugin_api::acp::ApprovalClass::Unattended,
                    }],
                    initial_mode: None,
                },
                failure_policy: AcpFailurePolicy::Refuse,
                transcript_shared_with_cli: None,
            }),
            ..Default::default()
        };
        let old_lines = consent_lines("acme.helper", 75, &integration).join("\n");
        assert!(!old_lines.contains("ACP model after a provider switch"));
        assert!(old_lines.contains("Provides ACP agent helper-acp"));
        let lines = consent_lines("acme.helper", 76, &integration).join("\n");
        for expected in [
            "Provides ACP agent helper-acp (Helper\\u{202e}) through proxy bin/pro\\u{1b}xy",
            "ACP aliases: helper-cli",
            "ACP adapter arguments: --stdio 'a\\u{1b}b' 'c d'",
            "ACP model after a provider switch: auto\\u{1b}",
            "ACP adapter: @acme/helper-acp@2.1.0",
            "ACP env forwarded: HELPER_KEY, HELPER_HOME (host only)",
            "ACP env defaults: HELPER_REGION=eu",
            "ACP compat: name @acme/helper-acp; min version 2.0.0; steering from 2.1.0",
            "ACP modes: auto (Unattended)",
            "ACP failure policy: refuse the session",
        ] {
            assert!(
                lines.contains(expected),
                "{expected:?} missing from\n{lines}"
            );
        }
        assert!(!lines.contains('\u{202e}') && !lines.contains('\u{1b}'));
        for (declared, answer) in [
            (None, None),
            (Some(true), Some("yes")),
            (Some(false), Some("no")),
        ] {
            let mut forking = integration.clone();
            forking.acp.as_mut().unwrap().structured_fork = declared;
            let lines = consent_lines("acme.helper", 76, &forking);
            assert_eq!(
                lines
                    .iter()
                    .find_map(|line| line.strip_prefix("  ACP Structured view fork: ")),
                answer
            );
        }
        let plain = AgentIntegrationContribution {
            acp: None,
            ..integration
        };
        assert!(!consent_lines("acme.helper", 76, &plain)
            .join("\n")
            .contains("ACP"));
    }

    #[test]
    fn consent_lines_disclose_the_declared_profile() {
        let mut integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            ..Default::default()
        };
        let without = consent_lines("acme.helper", 76, &integration);
        assert!(!without.iter().any(|line| line.contains("profile")));

        integration.profile = Some(AgentProfileDeclaration {
            todos: true,
            skills: true,
            subagent_tool_names: vec!["Task".into()],
            memory_path_regex: Some(r"/memory/.*\.md$".into()),
            mcp_title_separator: Some(": ".into()),
            free_text_options: Some(
                aoe_plugin_api::agent_integration::AgentFreeTextOptionsDeclaration {
                    selected: ">".into(),
                    labels: vec!["No, and tell me".into(), r#"Say "stop""#.into()],
                },
            ),
            clear_aliases: vec!["/reset".into()],
            yolo_mode_id: Some("bypass".into()),
            ..toml::from_str::<AgentProfileDeclaration>(
                r#"startup_banner = { gate = "helper cli", lines = ["^\\s*[|]", "tips, news"] }"#,
            )
            .unwrap()
        });
        let lines = consent_lines("acme.helper", 76, &integration);
        for expected in [
            "  profile: todos, skills",
            "    subagent tools: Task",
            r#"    startup banner lines dropped before auto-naming (when the text matches "helper cli"): "^\\s*[|]", "tips, news""#,
            "    memory path regex (runs in the browser):",
            r#"    mcp title separator: ": ""#,
            r#"    free-text options (highlighted by ">"): "No, and tell me", "Say \"stop\"""#,
            "    execution (applies only to a featured or core plugin):",
            "      clear aliases: /reset",
            "      YOLO mode id: bypass",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "{expected}: {lines:?}"
            );
        }
        assert_eq!(&lines[..without.len()], &without[..]);
    }

    #[test]
    fn consent_names_a_replaced_bundled_agent_only_for_a_reserved_takeover() {
        use aoe_plugin_api::agent_integration::AgentLaunchDeclaration;
        let declaration = |tool: &str, launch: bool| AgentIntegrationContribution {
            tool: tool.into(),
            command: Some(format!("{tool}-next")),
            launch: launch.then(AgentLaunchDeclaration::default),
            ..Default::default()
        };
        let replaces = |id: &str, entry: &AgentIntegrationContribution| {
            consent_lines(id, 76, entry)
                .into_iter()
                .find(|line| line.contains("Replaces bundled"))
        };
        assert_eq!(
            replaces("aoe.x", &declaration("claude", true)).as_deref(),
            Some("  Replaces bundled Claude Code support")
        );
        assert_eq!(
            replaces("aoe.x", &declaration("omp", true)).as_deref(),
            Some("  Replaces bundled Oh My Pi support")
        );
        assert_eq!(
            replaces("aoe.x", &declaration("antigravity", true)).as_deref(),
            Some("  Replaces bundled Antigravity CLI support")
        );
        for (id, entry) in [
            ("acme.x", declaration("claude", true)),
            ("aoe.x", declaration("claude", false)),
            ("aoe.x", declaration("codex", true)),
            ("aoe.x", declaration("zeta", true)),
        ] {
            assert_eq!(replaces(id, &entry), None, "{id} {}", entry.tool);
        }
        let named = AgentIntegrationContribution {
            display_name: Some("Z\u{1b}eta".into()),
            ..declaration("zeta", true)
        };
        assert!(consent_lines("acme.x", 76, &named)
            .iter()
            .any(|line| line == "  display name: Z\\u{1b}eta"));
    }

    #[test]
    fn consent_names_a_replaced_bundled_agent_for_an_acp_takeover() {
        use aoe_plugin_api::agent_integration::{AcpProxy, AgentLaunchDeclaration};
        let acp = |tool: &str, launch: bool| AgentIntegrationContribution {
            tool: tool.into(),
            command: launch.then(|| format!("{tool}-next")),
            launch: launch.then(AgentLaunchDeclaration::default),
            acp: Some(AcpDeclaration {
                structured_fork: None,
                id: tool.into(),
                aliases: Vec::new(),
                display_name: tool.into(),
                proxy: AcpProxy {
                    command: "bin/proxy".into(),
                    protocol_version: 2,
                    primitive_schema_version: 4,
                },
                adapter: None,
                adapter_args: Vec::new(),
                provider_switch_model: None,
                env: Default::default(),
                compat: None,
                profile: Default::default(),
                failure_policy: AcpFailurePolicy::Refuse,
                transcript_shared_with_cli: None,
            }),
            ..Default::default()
        };
        let count = |id: &str, entry: &AgentIntegrationContribution| {
            consent_lines(id, 76, entry)
                .iter()
                .filter(|line| line.contains("Replaces bundled"))
                .count()
        };
        assert_eq!(count("aoe.x", &acp("claude", false)), 1);
        assert_eq!(count("aoe.x", &acp("claude", true)), 1);
        assert_eq!(count("acme.x", &acp("claude", false)), 0);
        assert_eq!(count("aoe.x", &acp("zeta", false)), 0);
        // An id other than the tool is ignored at launch, so the approval does not promise it.
        let mut renamed = acp("claude", false);
        renamed.acp.as_mut().unwrap().id = "claude-next".into();
        assert_eq!(count("aoe.x", &renamed), 0);
        assert!(!consent_lines("aoe.x", 76, &renamed)
            .iter()
            .any(|line| line.contains("kept from the bundled adapter")));

        // A takeover with no env table keeps the bundled adapter's, and says so.
        let inherited = |id: &str, tool: &str| {
            consent_lines(id, 76, &acp(tool, false))
                .into_iter()
                .find(|line| line.contains("ACP env forwarded"))
        };
        let shown = inherited("aoe.x", "claude").unwrap();
        assert!(shown.contains("(kept from the bundled adapter)"));
        assert!(shown.contains("ANTHROPIC_API_KEY"));
        assert_eq!(inherited("acme.x", "claude"), None);
    }

    #[test]
    fn report_validation_rejects_wrong_identity_and_unsafe_reply_keys() {
        let mut valid = snapshot();
        assert!(validate_report(&valid, "host-test").is_ok());
        let mut status_only = valid.clone();
        status_only.prompt = None;
        status_only.reply_keys.clear();
        assert!(validate_report(&status_only, "host-test").is_ok());
        let mut valid_f1 = valid.clone();
        valid_f1.reply_keys = vec!["F1".into()];
        assert!(validate_report(&valid_f1, "host-test").is_ok());
        assert!(validate_report(&valid, "other").is_err());
        for key in ["F0", "F13", "F01", "Enter", "F12; echo unsafe"] {
            let mut changed = valid.clone();
            changed.reply_keys = vec![key.into()];
            assert!(validate_report(&changed, "host-test").is_err(), "{key}");
        }
        let mut duplicate = valid.clone();
        duplicate.reply_keys = vec!["F12".into(), "F12".into()];
        assert!(validate_report(&duplicate, "host-test").is_err());
        valid.status = AgentIntegrationStatus::Running;
        assert!(validate_report(&valid, "host-test").is_ok());
        sanitize_prompt(&mut valid);
        assert_eq!(valid.status, AgentIntegrationStatus::Running);
        assert!(valid.prompt.is_none());
    }

    #[test]
    fn allow_always_must_be_offered_by_the_provider() {
        let prompt = snapshot().prompt.unwrap();
        assert!(validate_response(
            &prompt,
            &AgentIntegrationResponse::Approval {
                choice: IntegrationApprovalChoice::AllowAlways,
            },
        )
        .is_err());
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn unavailable_incompatible_and_expired_reports_fail_closed() {
        let (_guard, base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
            r#"
            id = "acme.agent-integration"
            name = "Test Agent Integration"
            version = "0.1.0"
            api_version = 19
            capabilities = ["session.integration"]

            [[agent_integrations]]
            tool = "test-agent"
            provider_versions = ["^1.2"]
            "#,
        )
        .unwrap();
        let mut plugin = super::super::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        };
        assert!(matches!(
            read_report("host-test", "test-agent", &plugin, false, None).unwrap(),
            ReportRead::Absent
        ));
        let dir = dir_guard::open_instance_dir("host-test").unwrap();
        let leaf = format!("integration-{}.json", plugin.id());
        for version in ["1.1.9", "1.2.0", "1.9.0", "2.0.0", "1.2.3-rc.1", "unknown"] {
            let mut report = snapshot();
            report.provider_version = version.into();
            dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(&report).unwrap())
                .unwrap();
            let loaded = read_report("host-test", "test-agent", &plugin, false, None).unwrap();
            if matches!(version, "1.2.0" | "1.9.0") {
                assert!(matches!(loaded, ReportRead::Snapshot(_)), "{version}");
            } else {
                assert!(
                    matches!(loaded, ReportRead::UnsupportedVersion { .. }),
                    "{version} must stay a supported-version decision, not a malformed report"
                );
            }
        }
        let mut fresh = snapshot();
        fresh.provider_version = "1.2.3".into();
        for (replies, keys) in [
            (false, vec!["F12".to_string()]),
            (false, Vec::new()),
            (true, Vec::new()),
            (true, vec!["F12".to_string()]),
        ] {
            plugin.manifest.agent_integrations[0].replies = replies;
            fresh.reply_keys = keys;
            let has_keys = !fresh.reply_keys.is_empty();
            let mut wire = serde_json::to_value(&fresh).unwrap();
            if !has_keys {
                wire.as_object_mut().unwrap().remove("reply_keys");
            }
            dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(&wire).unwrap())
                .unwrap();
            let ReportRead::Snapshot(loaded) =
                read_report("host-test", "test-agent", &plugin, false, None).unwrap()
            else {
                panic!("a supported version must produce a snapshot");
            };
            assert_eq!(loaded.status, AgentIntegrationStatus::Waiting);
            assert_eq!(loaded.prompt.is_some(), replies && has_keys);
        }
        dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(&fresh).unwrap()).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(base.join("host-test").join(&leaf))
            .unwrap();
        file.set_modified(SystemTime::now() - REPORT_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        assert!(read_report("host-test", "test-agent", &plugin, false, None)
            .unwrap_err()
            .to_string()
            .contains("expired"));
        assert_eq!(
            session_status_override(true, false, None),
            Some(crate::session::Status::Unknown)
        );
        assert!(!base
            .join("host-test")
            .join(format!("integration-{}.reply.json", plugin.id()))
            .exists());
        let mut changed = snapshot();
        changed.provider_version = "1.3.0".into();
        assert!(!same_prompt(&snapshot(), &changed));
        // A restarted sandbox can reuse the pid, conversation and revision, so a
        // retained prompt only answers the launch that asked it.
        let mut earlier = snapshot();
        earlier.launch_id = Some("launch-a".into());
        let mut relaunched = earlier.clone();
        relaunched.launch_id = Some("launch-b".into());
        assert!(same_prompt(&earlier, &earlier.clone()));
        assert!(!same_prompt(&earlier, &relaunched));
    }

    /// A declaration per consumer of the shared contract: the bundled OMP
    /// provider and the featured Freebuf one.
    fn report_plugin() -> super::super::LoadedPlugin {
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
            r#"
            id = "acme.agent-integration"
            name = "Test Agent Integration"
            version = "0.1.0"
            api_version = 19
            capabilities = ["session.integration"]

            [[agent_integrations]]
            tool = "omp"
            provider_versions = ["^1.2"]

            [[agent_integrations]]
            tool = "freebuf"
            provider_versions = ["^1.2"]
            "#,
        )
        .unwrap();
        super::super::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }
    }

    fn report_failure(tool: &str, plugin: &super::super::LoadedPlugin) -> ReportFailure {
        read_report("host-test", tool, plugin, false, None)
            .expect_err("the report must be unusable")
    }

    /// A planted symlink or directory is not a report that has not arrived yet,
    /// so it is rejected instead of being logged as missing.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_non_regular_report_path_is_rejected() {
        let (_guard, base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let plugin = report_plugin();
        let _dir = dir_guard::open_instance_dir("host-test").unwrap();
        let path = base
            .join("host-test")
            .join(format!("integration-{}.json", plugin.id()));
        std::os::unix::fs::symlink("/tmp/elsewhere", &path).unwrap();
        let failure = report_failure("omp", &plugin);
        assert_eq!(failure.kind, ReportFailureKind::Rejected);
        assert!(failure.detail.contains("not a regular file"), "{failure}");
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            read_report("host-test", "omp", &plugin, false, None).unwrap(),
            ReportRead::Absent
        ));
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn a_sandboxed_report_is_bound_to_the_active_launch_and_readable_by_a_non_root_host() {
        let (_guard, base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let manifest = aoe_plugin_api::PluginManifest::from_toml_str(
            r#"
            id = "acme.sandboxed"
            name = "Sandboxed"
            version = "0.1.0"
            api_version = 19
            capabilities = ["session.integration"]

            [[agent_integrations]]
            tool = "test-agent"
            provider_versions = ["^1.2"]
            "#,
        )
        .unwrap();
        let plugin = super::super::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        };
        let dir = dir_guard::open_instance_dir("sandbox-test").unwrap();
        let leaf = format!("integration-{}.json", plugin.id());
        let mut report = snapshot();
        report.instance_id = "sandbox-test".into();
        report.provider_version = "1.2.3".into();
        report.launch_id = Some("launch-a".into());
        let path = base.join("sandbox-test").join(&leaf);
        dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(&report).unwrap()).unwrap();

        // A replaced launch's fresh report must not describe the new pane.
        let error = read_report(
            "sandbox-test",
            "test-agent",
            &plugin,
            true,
            Some("launch-b"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not for the active launch"), "{error}");
        // An unmanaged launch keeps no launch id, so its report is accepted and
        // held to the freshness bound alone.
        assert!(matches!(
            read_report("sandbox-test", "test-agent", &plugin, true, None).unwrap(),
            ReportRead::Snapshot(_)
        ));
        assert!(matches!(
            read_report(
                "sandbox-test",
                "test-agent",
                &plugin,
                true,
                Some("launch-a")
            )
            .unwrap(),
            ReportRead::Snapshot(_)
        ));

        // A container running as root writes as root; 0644 lets a non-root host
        // read it, and anything group- or world-writable stays rejected.
        use std::os::unix::fs::PermissionsExt;
        for (mode, accepted) in [(0o644, true), (0o664, false), (0o666, false)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let read = read_report(
                "sandbox-test",
                "test-agent",
                &plugin,
                true,
                Some("launch-a"),
            );
            assert_eq!(read.is_ok(), accepted, "mode {mode:o}");
        }
    }

    /// A launch AoE prepared without a native execution mints an id, exports it
    /// and records it, so its reports bind to that launch rather than to the
    /// freshness bound alone, and a restart's record replaces it.
    #[test]
    fn a_fallback_sandbox_launch_binds_reports_to_the_id_it_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let record = |launch_id: &str| {
            crate::session::test_support::sandbox_launch_record(dir.path(), launch_id)
        };
        let mut instance = Instance::new("sandbox-fallback", "/tmp");
        assert_eq!(active_launch(&instance), None);
        instance.sandbox_launch = Some(record("fallback-a"));
        assert_eq!(active_launch(&instance), Some("fallback-a"));
        instance.sandbox_launch = Some(record("fallback-b"));
        assert_eq!(
            active_launch(&instance),
            Some("fallback-b"),
            "a restart binds to its own launch"
        );
    }

    fn bundled_manifest(id: &str, api_version: u32, tool: &str, shape: &str) -> String {
        let launch = if shape.contains("launch") {
            "[agent_integrations.launch]\noneshot_flag = \"-p\"\n"
        } else {
            ""
        };
        let command = if shape.contains("command") {
            format!("command = \"{tool}-next\"\n")
        } else {
            String::new()
        };
        let capabilities = if shape.contains("status") {
            "capabilities = [\"session.integration\"]\n"
        } else {
            ""
        };
        format!(
            "id = \"{id}\"\nname = \"Takeover\"\nversion = \"1.0.0\"\napi_version = {api_version}\n{capabilities}\n[[agent_integrations]]\ntool = \"{tool}\"\n{command}{launch}"
        )
    }

    pub(crate) fn loaded_plugin(manifest: &str, enabled: bool) -> super::super::LoadedPlugin {
        super::super::LoadedPlugin {
            manifest: toml::from_str(manifest).unwrap(),
            enabled,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }
    }

    pub(crate) fn test_registry(
        plugins: &[(String, bool)],
    ) -> std::sync::Arc<super::super::PluginRegistry> {
        let loaded = plugins
            .iter()
            .map(|(manifest, enabled)| loaded_plugin(manifest, *enabled))
            .collect();
        std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(loaded))
    }

    fn antigravity_with_omp_capture(managed_argv: &str) -> DeclaredAgent {
        let manifest = bundled_manifest("aoe.x", 72, "antigravity", "launch command")
            + r#"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"
"# + managed_argv;
        let registry = test_registry(&[(manifest, true)]);
        declared_agent(registry, "antigravity", std::iter::empty()).unwrap()
    }

    #[test]
    fn antigravity_with_omp_capture_inherits_omp_argv() {
        antigravity_with_omp_capture("")
            .with_definition(|agent| {
                let argv = agent.managed_argv_table();
                assert!(argv.value_options.contains(&"--thinking"));
                assert!(argv.switches.contains(&"--verbose"));
            })
            .unwrap();
    }

    #[test]
    fn a_takeover_keeps_the_bundled_fork_unless_it_declares_one() {
        use crate::agents::ForkStrategy;
        let argv = "[agent_integrations.launch.managed_argv]\nswitches = [\"--verbose\", \"--fork-session\"]\n";
        let bundled = "--resume {parent} --fork-session --session-id {child}";
        for (fork, args) in [
            ("", bundled),
            (
                "[agent_integrations.launch.fork]\nargs = \"--branch {parent}\"\n",
                "--branch {parent}",
            ),
        ] {
            let manifest = bundled_manifest("aoe.x", 75, "claude", "launch command") + argv + fork;
            let registry = test_registry(&[(manifest, true)]);
            declared_agent(registry, "claude", std::iter::empty())
                .unwrap()
                .with_definition(|agent| {
                    assert_eq!(agent.fork_strategy, ForkStrategy::Template(args));
                    // The bundled fork flag never becomes an ordinary switch.
                    assert_eq!(agent.managed_argv_table().switches, ["--verbose"]);
                })
                .unwrap();
        }
    }

    #[test]
    fn an_opencode_takeover_without_yolo_or_fork_keeps_generation_probing() {
        use crate::agents::ForkStrategy;
        let manifest = bundled_manifest("aoe.x", 75, "opencode", "launch command");
        let registry = test_registry(&[(manifest, true)]);
        declared_agent(registry, "opencode", std::iter::empty())
            .unwrap()
            .with_definition(|agent| {
                assert!(agent.spans_agent_generations);
                assert_eq!(agent.legacy_help_flag(), "--fork");
                assert!(matches!(
                    agent.fork_strategy,
                    ForkStrategy::EitherGeneration { .. }
                ));
            })
            .unwrap();
    }

    /// A declared resume or fork flag stays a selector when the table is inherited or generic.
    #[test]
    fn declared_selectors_leave_an_inherited_argv_table() {
        let launch = "[agent_integrations.launch.fork]\nargs = \"--agent {parent}\"\n\
            [agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--model\"\n\
            [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
            host = \"pane_scoped\"\nsandbox = \"unsupported\"\n";
        for tool in ["zzzeta", "claude"] {
            let manifest = format!(
                "id = \"aoe.x\"\nname = \"X\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}\"\n{launch}"
            );
            declared_agent(test_registry(&[(manifest, true)]), tool, std::iter::empty())
                .unwrap()
                .with_definition(|agent| {
                    let argv = agent.managed_argv_table();
                    for flag in ["--agent", "--model"] {
                        assert!(argv.selector_flags.contains(&flag), "{tool} {flag}");
                        assert!(!argv.value_options.contains(&flag), "{tool} {flag}");
                    }
                })
                .unwrap();
        }
    }

    /// A takeover launches the fork it keeps, so that template's flags stay selectors.
    #[test]
    fn a_takeover_reads_the_fork_flags_it_keeps_as_selectors() {
        let launch = "[agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--pick\"\n\
            [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
            host = \"pane_scoped\"\nsandbox = \"unsupported\"\n";
        let own_fork = "[agent_integrations.launch.fork]\nargs = \"--branch {parent}\"\n";
        let claude = ["--resume", "--fork-session", "--session-id"];
        for (tool, fork, flags, kept) in [
            ("claude", "", &claude[..], true),
            ("omp", "", &["--fork"][..], true),
            ("opencode", "", &["--fork"][..], true),
            ("claude", own_fork, &["--session-id"][..], false),
        ] {
            let manifest = format!(
                "id = \"aoe.x\"\nname = \"X\"\nversion = \"1.0.0\"\napi_version = 75\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}\"\n{launch}{fork}"
            );
            declared_agent(test_registry(&[(manifest, true)]), tool, std::iter::empty())
                .unwrap()
                .with_definition(|agent| {
                    let argv = agent.managed_argv_table();
                    for flag in flags {
                        assert_eq!(argv.selector_flags.contains(flag), kept, "{tool} {flag}");
                    }
                })
                .unwrap();
        }
    }

    #[test]
    fn antigravity_with_omp_capture_keeps_omp_selectors_out_of_managed_options() {
        let declared = antigravity_with_omp_capture(
            r#"
[agent_integrations.launch.managed_argv]
value_options = ["--model", "--restore"]
switches = ["--verbose", "--session"]
"#,
        );
        declared
            .with_definition(|agent| {
                let argv = agent.managed_argv_table();
                assert_eq!(argv.value_options, ["--model"]);
                assert_eq!(argv.switches, ["--verbose"]);
                for flag in crate::session::capture::OMP_RESUME_STYLE_FLAGS {
                    assert!(argv.selector_flags.contains(&flag), "{flag}");
                }
            })
            .unwrap();

        let lines = consent_lines(
            declared.plugin_id(),
            declared.api_version(),
            declared.contribution(),
        );
        for (prefix, expected) in [
            (
                "  managed value options:",
                "  managed value options: --model",
            ),
            ("  managed switches:", "  managed switches: --verbose"),
        ] {
            assert_eq!(
                lines
                    .iter()
                    .find(|line| line.starts_with(prefix))
                    .map(String::as_str),
                Some(expected)
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn only_a_missing_featured_provider_makes_an_agent_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let featured = super::super::featured::FeaturedIndex::from_toml_str(
            "[plugins.\"acme.x\"]\nsource = \"gh:acme/x\"\nversions = {}\nprovides_agents = [\"xagent\", \"claude\"]\n",
        )
        .unwrap();
        let declaration = bundled_manifest("acme.x", 28, "xagent", "launch command");
        let cases = [
            ("xagent", vec![], true),
            // A bundled fallback keeps the agent launchable.
            ("claude", vec![], false),
            ("xagent", vec![(declaration.clone(), true)], false),
            // Installed but disabled: held, not missing.
            ("xagent", vec![(declaration, false)], false),
            ("unlisted", vec![], false),
            // The provider is installed but does not declare the agent: not missing.
            (
                "xagent",
                vec![(
                    bundled_manifest("acme.x", 28, "other", "launch command"),
                    false,
                )],
                false,
            ),
        ];
        for (tool, plugins, unavailable) in cases {
            let got = agent_availability(&test_registry(&plugins), &featured, tool);
            assert_eq!(got != AgentAvailability::Available, unavailable, "{tool}");
        }
        let missing = agent_availability(&test_registry(&[]), &featured, "xagent");
        assert_eq!(
            missing.install_hint().as_deref(),
            Some("aoe plugin install gh:acme/x")
        );
        // Installed on disk but skipped at load: not missing.
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.x");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), "").unwrap();
        let skipped = agent_availability(&test_registry(&[]), &featured, "xagent");
        assert_eq!(skipped, AgentAvailability::Available);
    }

    /// One predicate gates takeover for the catalog, declaration lookup, the
    /// declaration probe and the fallback listing, for both bundled tools.
    #[test]
    fn only_an_active_reserved_api21_launch_declaration_takes_over_a_fallback() {
        for tool in ["claude", "omp", "opencode", "antigravity"] {
            let full = |id: &str| bundled_manifest(id, 28, tool, "launch command");
            const AMBIGUOUS: usize = 7;
            // (plugins, taken over)
            let cases: Vec<(Vec<(String, bool)>, bool)> = vec![
                (vec![(full("acme.x"), true)], false),
                (vec![(full("aoe.x"), true)], true),
                (vec![(full("agent-of-empires.x"), true)], true),
                (vec![(full("aoe.x"), false)], false),
                (
                    vec![(bundled_manifest("aoe.x", 20, tool, "launch command"), true)],
                    false,
                ),
                (
                    vec![(bundled_manifest("aoe.x", 28, tool, "command"), true)],
                    false,
                ),
                (
                    vec![(bundled_manifest("aoe.x", 28, tool, "launch"), true)],
                    false,
                ),
                // Ambiguous: two eligible declarations keep the fallback.
                (vec![(full("aoe.x"), true), (full("aoe.y"), true)], false),
                // An ineligible neighbour does not make a reserved one ambiguous.
                (vec![(full("aoe.x"), true), (full("acme.y"), true)], true),
                (vec![(full("aoe.x"), true), (full("aoe.y"), false)], true),
            ];
            for (index, (plugins, expected)) in cases.iter().enumerate() {
                let registry = test_registry(plugins);
                let context = format!("{tool} case {index}");
                assert_eq!(
                    super::super::bundled_agents::taken_over(&registry, tool),
                    *expected,
                    "{context}"
                );
                assert_eq!(
                    declared_agent(registry.clone(), tool, std::iter::empty()).is_some(),
                    *expected,
                    "{context}"
                );
                assert_eq!(
                    catalog(
                        &registry,
                        crate::agents::builtin_tool_names(),
                        std::iter::empty()
                    )
                    .iter()
                    .any(|agent| agent.tool == tool),
                    // The catalog lists each eligible declaration; ambiguity drops both.
                    *expected,
                    "{context}"
                );
                // Ambiguity still declares the tool; it only keeps the fallback listed.
                assert_eq!(
                    registry_declares(&registry, tool),
                    *expected || index == AMBIGUOUS,
                    "{context}"
                );
            }
            let taken = test_registry(&[(full("aoe.x"), true)]);
            assert!(registry_declares(&taken, tool));
            assert_eq!(
                declared_agent(taken, tool, std::iter::empty())
                    .unwrap()
                    .plugin_id(),
                "aoe.x"
            );
        }
    }

    /// Aliases and names that merely contain a fallback name are never takeover names.
    #[test]
    fn a_name_that_only_contains_a_fallback_name_does_not_take_it_over() {
        let registry = test_registry(&[
            (
                bundled_manifest("aoe.x", 28, "claude-code", "launch command"),
                true,
            ),
            (
                bundled_manifest("aoe.y", 28, "omp-next", "launch command"),
                true,
            ),
            (
                bundled_manifest("aoe.z", 28, "antigravity-next", "launch command"),
                true,
            ),
        ]);
        for bundled in ["claude", "omp", "antigravity"] {
            assert!(!super::super::bundled_agents::taken_over(
                &registry, bundled
            ));
            assert!(declared_agent(registry.clone(), bundled, std::iter::empty()).is_none());
        }
        for reserved in ["claude-code", "my-claude"] {
            assert!(declared_agent(registry.clone(), reserved, std::iter::empty()).is_none());
        }
    }

    pub(crate) fn profile_manifest(id: &str, tool: &str, extra_profile: &str) -> String {
        format!(
            "id = \"{id}\"\nname = \"Profiled\"\nversion = \"1.0.0\"\napi_version = 75\n\n\
             [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n\
             [agent_integrations.launch]\noneshot_flag = \"-p\"\n\
             [agent_integrations.profile]\n{extra_profile}"
        )
    }

    #[test]
    fn a_plugin_profile_resolves_by_selection() {
        use crate::acp::agent_profiles::{resolve_for, to_wire, ProfileSource};
        // (plugins, tool, source, subagent tool names)
        type Case = (
            Vec<(String, bool)>,
            &'static str,
            ProfileSource,
            Vec<&'static str>,
        );
        let cases: Vec<Case> = vec![
            // A new tool id has no core entry: the plugin supplies the profile.
            (
                vec![(
                    profile_manifest("acme.new", "fresh", "subagent_tool_names = [\"Reset\"]\n"),
                    true,
                )],
                "fresh",
                ProfileSource::Plugin,
                vec!["Reset"],
            ),
            // An ordinary plugin cannot replace the bundled claude profile.
            (
                vec![(
                    profile_manifest("acme.x", "claude", "subagent_tool_names = [\"Wipe\"]\n"),
                    true,
                )],
                "claude",
                ProfileSource::Core,
                vec![],
            ),
            // A reserved plugin replaces it.
            (
                vec![(
                    profile_manifest("aoe.claude", "claude", "subagent_tool_names = [\"Wipe\"]\n"),
                    true,
                )],
                "claude",
                ProfileSource::Plugin,
                vec!["Wipe"],
            ),
            // A disabled plugin declares nothing.
            (
                vec![(
                    profile_manifest("acme.new", "fresh", "subagent_tool_names = [\"Reset\"]\n"),
                    false,
                )],
                "fresh",
                ProfileSource::Default,
                vec![],
            ),
            (vec![], "opencode", ProfileSource::Core, vec!["task"]),
            (vec![], "unknown", ProfileSource::Default, vec![]),
        ];
        for (index, (plugins, tool, source, names)) in cases.into_iter().enumerate() {
            let resolved = resolve_for(test_registry(&plugins), tool, std::iter::empty());
            let context = format!("case {index} {tool}");
            assert_eq!(resolved.source, source, "{context}");
            assert_eq!(resolved.profile.subagent_tool_names, names, "{context}");
            let wire = to_wire(&resolved.profile);
            assert_eq!(wire.subagent_tool_names, names, "{context}");
        }
    }

    #[test]
    fn approval_classification_reads_the_core_profile_only() {
        use crate::plugin::automation_policy::{classify_mode, ModeDecision};
        use aoe_plugin_api::acp::ApprovalClass::{Interactive, Unattended};
        // A plugin profile declared for the same tool id does not make an agent reviewed.
        let plugins = test_registry(&[(
            profile_manifest("aoe.fresh", "fresh", "subagent_tool_names = [\"Reset\"]\n"),
            true,
        )]);
        let registry = crate::acp::AgentRegistry::with_snapshot(&plugins);
        let session = crate::session::config::SessionConfig::default();
        let cases = [
            ("fresh", None, Unattended),
            ("fresh", Some("default"), Unattended),
            ("claude", None, Interactive),
            ("claude", Some("default"), Interactive),
        ];
        for (tool, mode, expected) in cases {
            assert_eq!(
                classify_mode(tool, mode, None, &registry, &session, "claude"),
                ModeDecision::Class(expected),
                "{tool} {mode:?}"
            );
        }
    }

    /// Only a reserved takeover of a bundled tool keeps the host secrets a provider pulls in.
    #[test]
    fn only_a_reserved_takeover_keeps_provider_forward_and_mounts() {
        let manifest = |id: &str, tool: &str| {
            format!(
                "id = \"{id}\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 76\n\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n\
                 [agent_integrations.launch]\noneshot_flag = \"-p\"\n\
                 [[agent_integrations.providers]]\nid = \"cloud\"\nlabel = \"Cloud\"\n\
                 env = {{ USE_CLOUD = \"1\" }}\nforward = [\"CLOUD_REGION\"]\n\
                 mounts = [{{ host_path = \".cloud/creds.json\", container_path = \".cloud/creds.json\" }}]\n"
            )
        };
        for (id, tool, secrets) in [("acme.x", "helper", false), ("aoe.claude", "claude", true)] {
            let registry = test_registry(&[(manifest(id, tool), true)]);
            let providers = registry_agent_providers(registry, tool, std::iter::empty());
            let [provider] = providers.as_slice() else {
                panic!("{id}: {providers:?}");
            };
            assert_eq!(provider.env["USE_CLOUD"], "1", "{id}");
            assert_eq!(provider.forward.is_empty(), !secrets, "{id}");
            assert_eq!(provider.mounts.is_empty(), !secrets, "{id}");
        }
    }

    #[test]
    fn provider_declarations_and_consent_require_api_76() {
        for (id, tool) in [("acme.helper", "helper"), ("aoe.claude", "claude")] {
            for api in [75, 76] {
                let manifest = format!(
                    "id = \"{id}\"\nname = \"Provider\"\nversion = \"1.0.0\"\napi_version = {api}\n\
                     [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{tool}-next\"\n\
                     [agent_integrations.launch]\noneshot_flag = \"-p\"\n\
                     [[agent_integrations.providers]]\nid = \"cloud\"\nlabel = \"Cloud\"\n\
                     env = {{ USE_CLOUD = \"1\" }}\nforward = [\"CLOUD_REGION\"]\n"
                );
                let plugins = test_registry(&[(manifest, true)]);
                let providers = registry_agent_providers(plugins.clone(), tool, std::iter::empty());
                let entry = &plugins.all()[0].manifest.agent_integrations[0];
                assert_eq!(
                    providers.iter().any(|provider| provider.id == "cloud"),
                    api == 76,
                    "{id} {api}"
                );
                let shown = consent_lines(id, api, entry).join("\n");
                assert_eq!(
                    shown.contains("  provider cloud (Cloud)"),
                    api == 76,
                    "{id} {api}: {shown}"
                );
            }
        }
    }

    #[test]
    fn inherited_provider_grants_require_api_76_and_preserve_api_75_env_approval() {
        let entry: AgentIntegrationContribution = toml::from_str(
            "tool = \"claude\"\ncommand = \"claude-next\"\n[launch]\noneshot_flag = \"-p\"\n\
             [acp]\nid = \"claude\"\ndisplay_name = \"Claude\"\nfailure_policy = \"refuse\"\n\
             [acp.proxy]\ncommand = \"bin/proxy\"\nprotocol_version = 1\nprimitive_schema_version = 3\n",
        )
        .unwrap();
        let mut env = crate::acp::AgentRegistry::builtin_env_for("claude").unwrap();
        env.allowlist.sort();
        env.host_only.sort();
        let released = aoe_plugin_api::PluginManifest::hash_bytes(
            &serde_json::to_vec(&vec![("claude", &env)]).unwrap(),
        );
        assert_eq!(
            inherited_env_policy("aoe.claude", 75, std::slice::from_ref(&entry)),
            Some(released)
        );
        assert_ne!(
            inherited_env_policy("aoe.claude", 75, std::slice::from_ref(&entry)),
            inherited_env_policy("aoe.claude", 76, std::slice::from_ref(&entry))
        );
        assert!(applied_providers("aoe.claude", 75, &entry).is_empty());
        assert!(!applied_providers("aoe.claude", 76, &entry).is_empty());
        for api in [75, 76] {
            let shown = consent_lines("aoe.claude", api, &entry).join("\n");
            assert_eq!(shown.contains("  provider "), api == 76, "{api}: {shown}");
            assert!(shown.contains("ACP env forwarded"), "{api}: {shown}");
        }
    }

    /// A plugin agent whose command runs Claude gets none of Claude's providers,
    /// which a custom agent running the same command inherits. A split agent's ACP and
    /// terminal lookups each follow what their own launch runs.
    #[test]
    fn a_plugin_agent_running_claude_inherits_no_providers() {
        let manifest = "id = \"acme.x\"\nname = \"P\"\nversion = \"1.0.0\"\napi_version = 74\n\
             [[agent_integrations]]\ntool = \"helper\"\ncommand = \"claude --model x\"\n\
             [agent_integrations.launch]\noneshot_flag = \"-p\"\n";
        let _registry = super::super::install_test_registry(vec![super::super::LoadedPlugin {
            manifest: toml::from_str(manifest).unwrap(),
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: super::super::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);
        let mut session = crate::session::config::SessionConfig::default();
        session
            .custom_agents
            .insert("my-x".into(), "claude --model x".into());
        let command = Some("claude --model x");
        for stored in [command, Some("claude --model y")] {
            assert!(session_agent_providers("helper", stored, &session).is_empty());
        }
        assert!(!session_agent_providers("my-x", command, &session).is_empty());
        let ids = |providers: Vec<AgentProvider>| -> Vec<String> {
            providers.into_iter().map(|p| p.id).collect()
        };
        let claude = ids(agent_providers("claude"));
        assert!(!claude.is_empty());
        // (agent, terminal command, ACP base, ACP runs Claude, terminal runs Claude)
        for (agent, command, base, acp, terminal) in [
            ("split-a", "codex --x", "claude", true, false),
            ("split-b", "claude --x", "codex", false, true),
        ] {
            session.custom_agents.insert(agent.into(), command.into());
            session.agent_detect_as.insert(agent.into(), base.into());
            let expected = |runs_claude: bool| {
                if runs_claude {
                    claude.clone()
                } else {
                    Vec::new()
                }
            };
            let reset =
                crate::acp::AgentRegistry::with_defaults().provider_switch_model(agent, &session);
            assert_eq!(reset.as_deref(), acp.then_some("default"), "{agent}");
            let ran = crate::session::config::container_config::resolve_active_agent(
                agent,
                Some(command),
                &session,
            );
            assert_eq!(ran.map(|a| a.name == "claude"), Some(terminal), "{agent}");
            assert_eq!(
                ids(session_agent_providers(agent, None, &session)),
                expected(acp)
            );
            assert_eq!(
                ids(session_agent_providers(agent, Some(command), &session)),
                expected(terminal),
                "{agent}"
            );
        }
    }

    /// A plugin's ACP id and aliases route through its tool's providers, which a
    /// custom agent or `agent_acp_cmd` entry of the tool's name shadows. A lookup
    /// keeps the list of the row the launch runs, also when a takeover removed the
    /// built-in row of a native name and when that list is empty.
    #[test]
    fn an_acp_agent_routes_through_its_paired_tools_providers() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("bin")).unwrap();
        std::fs::write(temp.path().join("bin/proxy"), "").unwrap();
        let acp = |id: &str, tool: &str, acp_id: &str, command: &str, providers: &str| {
            let manifest = format!(
                "id = \"{id}\"\nname = \"H\"\nversion = \"1.0.0\"\napi_version = 76\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\n{command}\
                 [agent_integrations.acp]\nid = \"{acp_id}\"\naliases = [\"{tool}-alias\"]\n\
                 display_name = \"H\"\nfailure_policy = \"refuse\"\n\
                 [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
                 protocol_version = 1\nprimitive_schema_version = 3\n{providers}"
            );
            super::super::LoadedPlugin {
                manifest: toml::from_str(&manifest).unwrap(),
                enabled: true,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: super::super::registry::ValidationState::Local,
                source: None,
                dir: Some(temp.path().to_path_buf()),
                manifest_hash: String::new(),
                granted: true,
            }
        };
        let helper = || {
            acp(
                "acme.helper",
                "helper",
                "helper-acp",
                "command = \"helper\"\n",
                "[[agent_integrations.providers]]\nid = \"cloud\"\nlabel = \"Cloud\"\n\
                 env = { USE_CLOUD = \"1\" }\n",
            )
        };
        let takeover = acp("aoe.claude", "claude", "claude", "", "");
        let mut previously_approved = takeover.clone();
        previously_approved.manifest.api_version = 75;
        let registry = std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(vec![
            helper(),
        ]));
        let replaced = std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(vec![
            helper(),
            takeover,
        ]));
        let lookup = |registry: &std::sync::Arc<super::super::PluginRegistry>,
                      agent: &str,
                      session: &crate::session::config::SessionConfig| {
            registry_acp_agent_providers(registry.clone(), agent, session)
                .map(|providers| providers.into_iter().map(|p| p.id).collect::<Vec<_>>())
        };
        let mut session = crate::session::config::SessionConfig::default();
        let old_api = std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(vec![
            previously_approved,
        ]));
        assert_eq!(lookup(&old_api, "claude", &session), Some(Vec::new()));
        let ids = |agent: &str, session: &crate::session::config::SessionConfig| {
            lookup(&registry, agent, session).unwrap_or_default()
        };
        for agent in ["helper", "helper-acp", "helper-alias"] {
            assert_eq!(ids(agent, &session), ["cloud"], "{agent}");
        }
        let claude = ids("claude", &session);
        assert!(!claude.is_empty());
        assert_eq!(ids("claude-code", &session), claude);
        // A user command may inherit; a blank one fails to launch, so it offers none.
        for (agent, command, expected) in [
            ("helper-acp", "my-acp --stdio", None),
            ("helper-acp", "  ", Some(Vec::new())),
            ("claude", "my-acp --stdio", Some(claude.clone())),
        ] {
            let mut custom = session.clone();
            custom.agent_acp_cmd.insert(agent.into(), command.into());
            assert_eq!(
                lookup(&registry, agent, &custom),
                expected,
                "{agent} {command}"
            );
        }
        // A configured base routes through the row the launch runs, an empty one included,
        // and so does the model a provider switch picks.
        // (registry, agent, base, expected, model)
        for (plugins, agent, base, expected, model) in [
            (
                &registry,
                "helper-acp",
                "claude",
                Some(claude.clone()),
                Some("default"),
            ),
            (&registry, "helper-acp", "codex", Some(Vec::new()), None),
            (
                &registry,
                "claude",
                "helper-acp",
                Some(claude.clone()),
                Some("default"),
            ),
            (
                &replaced,
                "claude",
                "helper-acp",
                Some(vec!["cloud".to_string()]),
                None,
            ),
            (&replaced, "claude-code", "codex", Some(Vec::new()), None),
        ] {
            let mut based = session.clone();
            based.agent_detect_as.insert(agent.into(), base.into());
            assert_eq!(lookup(plugins, agent, &based), expected, "{agent} {base}");
            let reset = crate::acp::AgentRegistry::with_snapshot(plugins)
                .provider_switch_model(agent, &based);
            assert_eq!(reset.as_deref(), model, "{agent} {base}");
        }
        // The user's own command declares no model, whatever it inherits.
        let mut own = session.clone();
        own.agent_acp_cmd
            .insert("helper-acp".into(), "my-acp --stdio".into());
        own.agent_detect_as
            .insert("helper-acp".into(), "claude".into());
        let registry_of = crate::acp::AgentRegistry::with_snapshot;
        assert_eq!(
            registry_of(&registry).provider_switch_model("helper-acp", &own),
            None
        );
        session
            .custom_agents
            .insert("helper".into(), "my-helper".into());
        assert!(ids("helper-acp", &session).is_empty());
    }

    #[test]
    fn a_custom_agent_named_like_a_plugin_tool_gets_no_plugin_profile() {
        use crate::acp::agent_profiles::{client_profile, resolve_for, ProfileSource};
        let registry = test_registry(&[(
            profile_manifest(
                "aoe.fresh",
                "fresh",
                "subagent_tool_names = [\"Reset\"]\n\
                 mcp_title_separator = \" | \"\n\
                 free_text_options = { selected = \">\", labels = [\"Other\"] }\n",
            ),
            true,
        )]);
        let plugin = resolve_for(registry.clone(), "fresh", std::iter::empty());
        assert_eq!(plugin.source, ProfileSource::Plugin);
        assert_eq!(plugin.profile.subagent_tool_names, ["Reset"]);

        let custom = resolve_for(registry.clone(), "fresh", ["fresh"]);
        assert_eq!(custom.source, ProfileSource::Default);
        assert!(custom.profile.subagent_tool_names.is_empty());

        let agents = crate::acp::AgentRegistry::with_snapshot(&registry);
        let mut session = crate::session::config::SessionConfig::default();
        assert_eq!(
            client_profile(registry.clone(), &agents, "fresh", &session).subagent_tool_names,
            ["Reset"]
        );
        session
            .custom_agents
            .insert("fresh".into(), "my-fresh".into());
        assert!(client_profile(registry.clone(), &agents, "fresh", &session)
            .subagent_tool_names
            .is_empty());

        // The wire profile every endpoint serves goes through the same names.
        let wire = |session: &crate::session::config::SessionConfig| {
            crate::acp::agent_profiles::to_wire(&client_profile(
                registry.clone(),
                &agents,
                "fresh",
                session,
            ))
        };
        assert!(wire(&session).subagent_tool_names.is_empty());
        assert!(wire(&session).free_text_options.is_none());
        assert!(wire(&session).mcp_title_separator.is_none());
        let plugin_only = crate::session::config::SessionConfig::default();
        assert_eq!(wire(&plugin_only).subagent_tool_names, ["Reset"]);
        assert_eq!(
            wire(&plugin_only).mcp_title_separator.as_deref(),
            Some(" | ")
        );
        assert_eq!(
            wire(&plugin_only)
                .free_text_options
                .map(|options| options.labels),
            Some(vec!["Other".to_string()])
        );
        assert!(wire(&plugin_only).memory_path_bounded);
    }

    #[test]
    fn a_plugin_profile_keeps_no_host_trust_fields() {
        use crate::acp::agent_profiles::resolve_for;
        let registry = test_registry(&[(
            profile_manifest("aoe.claude", "claude", "todos = true\n"),
            true,
        )]);
        let profile = resolve_for(registry, "claude", std::iter::empty()).profile;
        assert!(profile.todos);
        assert_eq!(profile.mcp_prefixes, ["mcp__"]);
        assert!(profile.native_config_agent.is_none());
        assert!(profile.mcp_env_refs.is_none());
    }

    struct IsolatedRegistry {
        _featured: crate::session::test_support::EnvGuard,
        _env: crate::session::test_support::EnvGuard,
        _reload: super::super::ReloadRegistryOnDrop,
        home: tempfile::TempDir,
    }

    fn isolated_registry() -> IsolatedRegistry {
        let home = tempfile::tempdir().unwrap();
        let env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.path()),
            ("XDG_CONFIG_HOME", home.path()),
            ("USERPROFILE", home.path()),
        ]);
        IsolatedRegistry {
            _featured: crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]),
            _env: env,
            _reload: super::super::ReloadRegistryOnDrop,
            home,
        }
    }

    /// Takeover and restoration follow the live registry in one process, for
    /// both fallbacks: a non-reserved plugin is ignored, a reserved one takes
    /// over, and disabling or uninstalling it restores the fallback.
    #[test]
    #[serial_test::serial]
    fn a_reserved_takeover_hides_the_fallback_until_it_is_disabled_or_removed() {
        let isolated = isolated_registry();
        for tool in ["claude", "omp", "opencode", "antigravity"] {
            let manifest = |id: &str| bundled_manifest(id, 28, tool, "launch command");
            let listed = || crate::agents::listed_agents().any(|agent| agent.name == tool);
            let mut instance = Instance::new("takeover", isolated.home.path().to_str().unwrap());
            instance.tool = tool.into();
            let fallback = |expected: bool| {
                assert_eq!(listed(), expected, "{tool} listing");
                assert_eq!(crate::agents::get_agent(tool).is_some(), expected, "{tool}");
                // The fallback identity outlives the takeover.
                assert_eq!(
                    crate::agents::native_definition(tool).map(|agent| agent.name),
                    Some(tool)
                );
                assert_eq!(
                    super::super::bundled_agents::definition(tool).map(|agent| agent.name),
                    Some(tool)
                );
                assert_eq!(instance.declared_agent().is_none(), expected, "{tool}");
            };

            super::super::reload_registry();
            fallback(true);
            install_test_manifest("acme.x", &manifest("acme.x"));
            super::super::reload_registry();
            fallback(true);
            assert!(declared_agent(super::super::registry(), tool, std::iter::empty()).is_none());

            install_test_manifest("aoe.x", &manifest("aoe.x"));
            super::super::reload_registry();
            fallback(false);
            let declared = declared_agent(super::super::registry(), tool, std::iter::empty())
                .expect("the reserved plugin provides the tool");
            assert_eq!(declared.plugin_id(), "aoe.x");

            crate::session::update_config(|config| {
                config.plugins.get_mut("aoe.x").unwrap().enabled = false;
            })
            .unwrap();
            super::super::reload_registry();
            fallback(true);

            crate::session::update_config(|config| {
                config.plugins.get_mut("aoe.x").unwrap().enabled = true;
            })
            .unwrap();
            super::super::reload_registry();
            fallback(false);

            for id in ["aoe.x", "acme.x"] {
                std::fs::remove_dir_all(super::super::plugins_dir().unwrap().join(id)).unwrap();
                crate::session::update_config(|config| {
                    config.plugins.remove(id);
                })
                .unwrap();
            }
            super::super::reload_registry();
            fallback(true);
        }
    }

    /// A configured custom agent or command override of the bundled name keeps
    /// the plugin out, and a wrapper that only inherits the identity through
    /// `agent_detect_as` keeps the native fallback with or without a takeover.
    ///
    /// The wrapper keeps the native identity for mounts, stores, trust and
    /// capture. Status and display name already resolve through the plugin.
    #[test]
    #[serial_test::serial]
    fn custom_agents_and_detect_as_resolve_the_fallback_around_a_takeover() {
        let isolated = isolated_registry();
        for tool in ["claude", "omp", "antigravity"] {
            let wrapper = format!("work-{tool}");
            let mut session = crate::session::config::SessionConfig::default();
            session.agent_detect_as.insert(wrapper.clone(), tool.into());
            session
                .custom_agents
                .insert(wrapper.clone(), format!("{tool} --verbose"));
            let identity = |command: Option<&str>| {
                crate::session::config::container_config::resolve_active_agent(
                    &wrapper, command, &session,
                )
                .map(|agent| agent.name)
            };
            let own_declaration = |custom: bool, overridden: bool| {
                crate::session::update_config(|config| {
                    config.session.custom_agents.clear();
                    config.session.agent_command_override.clear();
                    if custom {
                        config
                            .session
                            .custom_agents
                            .insert(tool.into(), format!("/opt/{tool}-wrapper"));
                    }
                    if overridden {
                        config
                            .session
                            .agent_command_override
                            .insert(tool.into(), format!("/opt/{tool}-override"));
                    }
                })
                .unwrap();
                let mut instance = Instance::new("guards", isolated.home.path().to_str().unwrap());
                instance.tool = tool.into();
                instance.declared_agent().is_some()
            };

            super::super::reload_registry();
            assert_eq!(identity(None), Some(tool), "{tool} fallback");
            assert_eq!(identity(Some(&format!("{tool} --verbose"))), Some(tool));

            install_test_manifest(
                "aoe.x",
                &bundled_manifest("aoe.x", 28, tool, "launch command"),
            );
            super::super::reload_registry();
            assert!(crate::agents::get_agent(tool).is_none());
            // Inheritance names the retained native identity, never the declaration.
            assert_eq!(identity(None), Some(tool), "{tool} takeover");
            assert_eq!(identity(Some(&format!("{tool} --verbose"))), Some(tool));

            assert!(own_declaration(false, false));
            assert!(!own_declaration(true, false), "#5560 custom name guard");
            assert!(
                !own_declaration(false, true),
                "#5546 command override guard"
            );

            std::fs::remove_dir_all(super::super::plugins_dir().unwrap().join("aoe.x")).unwrap();
            crate::session::update_config(|config| {
                config.plugins.remove("aoe.x");
            })
            .unwrap();
        }
    }

    #[test]
    fn a_takeover_inherits_startup_turns_for_omp_grammar_or_replaces_them() {
        let tables = |tool: &str, launch: &str| {
            let manifest = toml::from_str(&format!(
                "id = \"aoe.omp-test\"\nname = \"OMP test\"\nversion = \"1.0.0\"\n\
                 api_version = 75\n[[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"omp\"\n\
                 [agent_integrations.launch]\n{launch}"
            ))
            .unwrap();
            let registry =
                std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(vec![
                    super::super::LoadedPlugin {
                        manifest,
                        enabled: true,
                        trust: aoe_plugin_api::TrustLevel::Community,
                        validation: super::super::registry::ValidationState::Local,
                        source: None,
                        dir: None,
                        manifest_hash: String::new(),
                        granted: true,
                    },
                ]));
            declared_agent(registry, tool, std::iter::empty())
                .unwrap()
                .with_definition(|definition| {
                    definition.startup_turns.map(|turns| {
                        let owned = |list: &[&str]| {
                            list.iter()
                                .map(|flag| (*flag).to_owned())
                                .collect::<Vec<_>>()
                        };
                        (owned(turns.value_options), owned(turns.switches))
                    })
                })
                .unwrap()
                .unwrap()
        };
        let omp_capture = "resume = { kind = \"flag\", flag = \"--resume\" }\n\
             capture = { backend = \"omp\", host = \"pane_scoped\", sandbox = \"pane_scoped\" }";
        let managed = "[agent_integrations.launch.managed_argv]\n\
             value_options = [\"-t\"]\nswitches = [\"--custom\"]\n";
        let declared = "[agent_integrations.launch.startup_turns]\nswitches = [\"--custom\"]\n";
        for (tool, launch, model, t_option, yolo, custom) in [
            ("omp", "", true, false, true, false),
            ("omp", managed, true, true, true, true),
            ("omp", declared, true, false, true, true),
            ("my-omp", omp_capture, true, false, true, false),
            ("my-helper", declared, true, false, true, true),
        ] {
            let (values, switches) = tables(tool, launch);
            for (expected, list, flag) in [
                (model, &values, "--model"),
                (model, &values, "-m"),
                (true, &values, "--agent"),
                (t_option, &values, "-t"),
                (yolo, &switches, "--yolo"),
                (custom, &switches, "--custom"),
            ] {
                assert_eq!(expected, list.iter().any(|f| f == flag), "{tool}: {flag}");
            }
        }
    }

    #[test]
    fn a_store_that_differs_from_the_bundled_fallback_refuses_the_declaration() {
        let layout = |value: &str| format!("transcript = \"{value}\"\n");
        let bundled = layout("projects/{cwd}/{id}.jsonl");
        let other = layout("sessions/{cwd}/{id}.jsonl");
        for (tool, id, var, dir, extra, applies) in [
            (
                "claude",
                "aoe.x",
                "CLAUDE_CONFIG_DIR",
                ".claude",
                None,
                true,
            ),
            (
                "claude",
                "aoe.x",
                "CLAUDE_CONFIG_DIR",
                ".claude",
                Some(&bundled),
                true,
            ),
            (
                "claude",
                "aoe.x",
                "CLAUDE_CONFIG_DIR",
                ".claude",
                Some(&other),
                false,
            ),
            ("claude", "aoe.x", "CODEX_HOME", ".ssh", None, false),
            (
                "claude",
                "acme.x",
                "CLAUDE_CONFIG_DIR",
                ".claude",
                None,
                false,
            ),
            ("example", "acme.x", "EXAMPLE_HOME", ".example", None, false),
        ] {
            let extra = extra.map_or("", String::as_str);
            let manifest = format!(
                "{}[agent_integrations.store]\nconfig_dir_env = \"{var}\"\ndefault_dir = \"{dir}\"\npin_per_conversation = true\n{extra}",
                bundled_manifest(id, 75, tool, "launch command")
            );
            let registry = test_registry(&[(manifest, true)]);
            let plugin = &registry.all()[0];
            let entry = &plugin.manifest.agent_integrations[0];
            assert_eq!(
                launch_declaration_applies(plugin, entry),
                applies,
                "{id} {var} {extra}"
            );
            assert_eq!(
                acp_declaration_applies(plugin, entry),
                applies,
                "{id} {var} {extra}"
            );
            let agent = declared_agent(registry.clone(), tool, std::iter::empty());
            assert_eq!(agent.is_some(), applies, "{id} {var} {extra}");
        }
    }
}
