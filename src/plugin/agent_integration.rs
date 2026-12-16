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
    AgentIntegrationContribution, AgentKeyDeclaration, AgentProfileDeclaration,
    AgentResumeDeclaration, AgentTrustValue, AgentYoloDeclaration,
};
use aoe_plugin_api::agent_integration::{
    AgentIntegrationPrompt, AgentIntegrationReply, AgentIntegrationResponse,
    AgentIntegrationSnapshot, AgentIntegrationStatus, IntegrationApprovalChoice,
};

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
    crate::agents::resolve_builtin_tool_name(tool)
        .filter(|_| !super::bundled_agents::contains(tool))
}

/// Whether `entry` is a complete launch declaration for a bundled fallback's tool.
fn claims_bundled(entry: &AgentIntegrationContribution) -> bool {
    super::bundled_agents::contains(&entry.tool)
        && entry.launch.is_some()
        && entry.command.is_some()
}

/// Whether `entry` of an active `plugin` is a usable launch declaration. A
/// bundled fallback is replaced only by a reserved-namespace API 21 launch
/// declaration for its exact tool name; every other name is unrestricted.
fn launch_declaration_applies(
    plugin: &super::LoadedPlugin,
    entry: &AgentIntegrationContribution,
) -> bool {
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
pub(crate) fn resolve_declared_tool<'a>(
    registry: &super::PluginRegistry,
    command: &str,
    custom_names: impl IntoIterator<Item = &'a str> + Clone,
) -> Result<String, Option<String>> {
    let builtins = crate::agents::builtin_tool_names;
    let active = catalog(registry, builtins(), custom_names.clone());
    let lifted = lifted_catalog(registry, builtins(), custom_names);
    let named = |agents: &[PluginAgent<'_>]| agents.iter().any(|agent| agent.tool == command);
    if named(&active) {
        return Ok(command.to_owned());
    }
    if !named(&lifted) {
        if let Some(agent) = resolve_among(registry, active, command) {
            return Ok(agent.tool.to_owned());
        }
    }
    Err(resolve_among(registry, lifted, command)
        .filter(|agent| held_by_remote(registry, agent))
        .map(|agent| remote_held_reason(&agent)))
}

fn resolve_among<'r>(
    registry: &'r super::PluginRegistry,
    candidates: Vec<PluginAgent<'r>>,
    command: &str,
) -> Option<PluginAgent<'r>> {
    if let Some(named) = candidates.iter().find(|agent| agent.tool == command) {
        return Some(*named);
    }
    let words = shell_words::split(command).ok()?;
    let prefix = aoe_plugin_api::agent_integration::launch_prefix(command);
    let executable = prefix
        .as_ref()
        .and_then(|(words, _)| words.last().copied())
        .or_else(|| words.first().map(String::as_str))?;
    let basename = std::path::Path::new(executable).file_name()?.to_str()?;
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
            .chain(declared_executable)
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
pub(crate) struct DeclaredAgent {
    registry: std::sync::Arc<super::PluginRegistry>,
    plugin_index: usize,
    entry_index: usize,
}

impl DeclaredAgent {
    pub(crate) fn contribution(
        &self,
    ) -> &aoe_plugin_api::agent_integration::AgentIntegrationContribution {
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
        self.with_definition(|definition| {
            definition
                .session_support
                .and_then(|support| support.capture)
                .is_some_and(|capture| {
                    capture.backend == crate::agents::SessionCaptureBackend::ExtensionSidecar
                        && capture.sandbox == crate::agents::SessionCaptureContext::PaneScoped
                })
        })
        .unwrap_or(false)
    }

    /// Whether this declaration's provider writes into the session's hook
    /// directory: it reports provider status, installs hook publishers, or
    /// publishes the conversation id from a sandbox. A launch-only declaration
    /// does none of these.
    pub(crate) fn writes_session_hook_dir(&self) -> bool {
        self.reports_status()
            || self.contribution().hooks.is_some()
            || self.publishes_sandbox_sidecar()
    }

    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.registry, &other.registry)
            && self.plugin_index == other.plugin_index
            && self.entry_index == other.entry_index
    }

    pub(crate) fn while_current<R>(&self, operation: impl FnOnce() -> R) -> Option<R> {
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

    pub(crate) fn with_definition<R>(
        &self,
        use_agent: impl FnOnce(&crate::agents::AgentDef) -> R,
    ) -> Option<R> {
        let entry = self.contribution();
        let data = super::agent_definition::DefinitionData::new(entry);
        let status = self.registry.all()[self.plugin_index]
            .manifest
            .capabilities
            .iter()
            .any(|capability| capability.as_str() == "session.integration");
        let mut definition = data.definition(entry, status)?;
        // A manifest declares no fork mechanism, so a declaration that takes
        // over a bundled tool keeps that fallback's: without it AoE reads a
        // `--fork` launch as one that honours a reserved child id, and adopts a
        // placeholder the agent never learns.
        if let Some(fallback) = super::bundled_agents::definition(&entry.tool) {
            definition.fork_strategy = fallback.fork_strategy;
            definition.fork_host_only = fallback.fork_host_only;
        }
        Some(use_agent(&definition))
    }

    pub(crate) fn plugin_id(&self) -> &str {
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
pub(crate) fn transcript_provider(instance: &Instance) -> Option<DeclaredAgent> {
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
        .filter(|agent| agent.plugin_id() == plugin)
        .is_some_and(|agent| agent.contribution().session_id.is_some())
}

pub(crate) fn declared_agent<'a>(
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

/// The launch command and ready markers the declaration owning `tool` provides,
/// or `None` when no active plugin declares the name or a configured custom
/// agent claims it. Empty markers mean the input box cannot be told from a
/// dialog.
pub(crate) fn declared_launch<'a>(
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
fn display_arg(arg: &str) -> String {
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
    let acp_takeover = integration.acp.as_ref().is_some_and(|acp| {
        super::bundled_agents::contains(&integration.tool) && acp.id == integration.tool
    });
    (claims_bundled(integration) || acp_takeover)
        && aoe_plugin_api::PluginId::new(plugin_id).is_ok_and(|id| id.is_reserved_namespace())
}

/// Digest of the bundled env every inheriting takeover in `integrations` keeps,
/// so a grant is bound to it. `None` when no takeover inherits.
pub(crate) fn inherited_env_policy(
    plugin_id: &str,
    integrations: &[AgentIntegrationContribution],
) -> Option<String> {
    let inherited: Vec<(String, AcpEnv)> = integrations
        .iter()
        .filter(|integration| {
            integration
                .acp
                .as_ref()
                .is_some_and(|acp| acp.env == AcpEnv::default())
                && takes_over(plugin_id, integration)
        })
        .filter_map(|integration| {
            let env = crate::acp::AgentRegistry::builtin_env_for(&integration.tool)?;
            Some((integration.tool.clone(), env))
        })
        .collect();
    inherited_env_digest(inherited)
}

/// `sha256:<hex>` over the tool-sorted envs, with each env's lists sorted.
pub(super) fn inherited_env_digest(mut inherited: Vec<(String, AcpEnv)>) -> Option<String> {
    if inherited.is_empty() {
        return None;
    }
    inherited.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, env) in &mut inherited {
        env.allowlist.sort();
        env.host_only.sort();
    }
    let bytes = serde_json::to_vec(&inherited).expect("env serializes");
    Some(aoe_plugin_api::PluginManifest::hash_bytes(&bytes))
}

/// A literal in double quotes, so a value holding `, ` can't read as two.
fn quoted(value: &str) -> String {
    format!(
        "\"{}\"",
        display_command(&value.replace('\\', "\\\\").replace('"', "\\\""))
    )
}

/// Display every declaration without interpreting its contents as terminal control sequences.
pub fn consent_lines(plugin_id: &str, integration: &AgentIntegrationContribution) -> Vec<String> {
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
        ] {
            if let Some(flag) = flag {
                flags.push(format!("{name} {}", display_command(flag)));
            }
        }
        if let Some(yolo) = &launch.yolo {
            flags.push(match yolo {
                AgentYoloDeclaration::Flag { flag } => format!("yolo {}", display_command(flag)),
                AgentYoloDeclaration::Always => "yolo always".to_string(),
                AgentYoloDeclaration::Env { key, value } => {
                    format!("yolo {}={}", display_command(key), display_command(value))
                }
            });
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
        if !launch.env.is_empty() {
            // The value is quoted as well as escaped: unquoted, one entry whose
            // value holds `, KEY=` reads as two, and this prompt is the only
            // place the user sees what they are approving.
            lines.push(format!(
                "  launch environment: {}",
                launch
                    .env
                    .iter()
                    .map(|(key, value)| format!("{}={value:?}", display_command(key)))
                    .collect::<Vec<_>>()
                    .join(", ")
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
        if let Some(capture) = &launch.capture {
            lines.push(format!(
                "  capture: {:?} (host {:?}, sandbox {:?})",
                capture.backend, capture.host, capture.sandbox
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
        lines.push(format!(
            "  trust: writes {} = {} into ~/{}{} (sandbox: {:?}); kept on uninstall",
            display_command(&trust.pointer),
            match &trust.value {
                AgentTrustValue::Bool(value) => value.to_string(),
                AgentTrustValue::String(value) => format!("{:?}", display_command(value)),
            },
            display_command(&trust.file),
            relocated,
            trust.sandbox
        ));
    }
    if let Some(acp) = &integration.acp {
        let inherited = takes_over
            .then(|| crate::acp::AgentRegistry::builtin_env_for(&integration.tool))
            .flatten();
        lines.extend(acp_consent_lines(acp, inherited));
    }
    lines
}

/// `inherited` is the bundled adapter's env a takeover keeps when it declares none.
fn acp_consent_lines(acp: &AcpDeclaration, inherited: Option<AcpEnv>) -> Vec<String> {
    let mut lines = vec![format!(
        "  Provides ACP agent {} ({}) through proxy {}",
        display_command(&acp.id),
        display_command(&acp.display_name),
        display_command(&acp.proxy.command)
    )];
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
    if let Some(adapter) = &acp.adapter {
        lines.push(format!(
            "    ACP adapter: {}@{}",
            display_command(&adapter.upstream_package),
            display_command(&adapter.upstream_pin)
        ));
        lines.push(format!(
            "    ACP adapter directory: {}",
            display_command(&adapter.package_dir)
        ));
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
        ("schedule titles", &titles.schedule_names),
        ("harness titles", &titles.harness_names),
        ("workflow titles", &titles.workflow_names),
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
            options
                .labels
                .iter()
                .map(|label| quoted(label))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    lines
}

/// Tools of active declarations that carry hooks or trust, in plugin order.
pub(crate) fn hook_declaring_tools(registry: &super::PluginRegistry) -> Vec<String> {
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
    let mut declared: Vec<(&str, Vec<crate::tmux::detect::DeclaredRule>)> = Vec::new();
    for plugin in registry.active() {
        for entry in &plugin.manifest.agent_integrations {
            if entry.command.is_none()
                || !launch_declaration_applies(plugin, entry)
                || (reserved_builtin(&entry.tool).is_some()
                    && !builtin_accepts_declared_pane_rules(&entry.tool))
            {
                continue;
            }
            *claims.entry(entry.tool.as_str()).or_default() += 1;
            let Some(pane) = entry
                .detection
                .as_ref()
                .and_then(|detection| detection.pane.as_ref())
            else {
                continue;
            };
            let rules = pane.iter().filter_map(pane_rule).collect();
            declared.push((entry.tool.as_str(), rules));
        }
    }
    crate::tmux::detect::install_declared_pane_rules(
        declared
            .into_iter()
            .filter(|(tool, _)| claims[tool] == 1)
            .map(|(tool, rules)| (tool.to_string(), rules))
            .collect(),
    );
}

/// A built-in whose own pane read was retired can still take a plugin's declared
/// rules; built-ins with a core manifest or pane parser keep precedence.
fn builtin_accepts_declared_pane_rules(tool: &str) -> bool {
    crate::agents::native_definition(tool).is_some_and(|agent| {
        !crate::tmux::status_detection::has_builtin_pane_detector(agent)
            && !crate::tmux::detect::has_manifest(tool)
    })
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
    let registry = super::registry();
    match provider(&registry, &instance.tool) {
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
        agent.has_capability(super::session_api::CAP_SESSION_TRANSCRIPT_PROVIDE)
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
    let replaced = |command: &String| !command.trim().is_empty();
    match effective_config(instance) {
        Ok(config) => {
            if config.session.custom_agents.get(tool).is_some_and(replaced) {
                CustomOwnership::Custom
            } else {
                CustomOwnership::Plugin
            }
        }
        Err(()) => CustomOwnership::Unavailable,
    }
}

/// Changes to these files invalidate the cached effective configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ConfigStamp {
    /// No directory entry, which a reader resolves as no file at all.
    Absent,
    /// An entry whose target cannot be read: a dangling symlink or an
    /// unreadable path. The reader attempts it and fails, so it must not share
    /// `Absent`'s key with a deleted file.
    Unreadable,
    /// Target metadata of the file the reader opens.
    Readable {
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        mode: u32,
    },
}

fn stamp(path: &std::path::Path) -> ConfigStamp {
    use std::os::unix::fs::MetadataExt;
    // Entry presence is stamped separately from target metadata: `chmod 000`
    // makes a fresh read fail while mtime can stay untouched, so mode and ctime
    // are part of it, and a dangling symlink has no target metadata to stamp.
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ConfigStamp::Absent;
        }
        // A denied directory hides whether the reader's file exists at all, so
        // it must not share `Absent`'s key with a deleted file.
        Err(_) => return ConfigStamp::Unreadable,
    }
    match std::fs::metadata(path) {
        Ok(meta) => ConfigStamp::Readable {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mode: meta.mode(),
        },
        Err(_) => ConfigStamp::Unreadable,
    }
}

/// Global, state and profile config, resolved once per file-state change.
/// The status poll runs this per session per tick, so an uncached read would
/// reparse every TOML file each time.
///
/// One entry per configuration identity: a stamp change replaces the previous
/// snapshot rather than accumulating one full `Config` per historical edit.
///
/// The repo layer is deliberately absent. Repo `custom_agents` merges to empty,
/// so it cannot change ownership, while reading it opens a git repository per
/// call and would let a malformed repo file fail a proven decision closed.
fn effective_config(instance: &Instance) -> Result<std::sync::Arc<crate::session::Config>, ()> {
    config_for_profile(&instance.effective_profile())
}

fn config_for_profile(profile: &str) -> Result<std::sync::Arc<crate::session::Config>, ()> {
    type Identity = (std::path::PathBuf, String);
    type CacheKey = (Identity, Vec<ConfigStamp>);
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<
            std::collections::HashMap<CacheKey, std::sync::Arc<crate::session::Config>>,
        >,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    let profile = profile.to_string();
    let global_path = crate::session::config::config_path().map_err(|_| ())?;
    let profile_dir = crate::session::get_profile_dir_path(&profile).map_err(|_| ())?;
    let identity = (global_path.clone(), profile.clone());
    let stamps = config_stamps(&global_path, &profile_dir);
    let key = (identity.clone(), stamps.clone());

    {
        let cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(config) = cache.get(&key) {
            return Ok(config.clone());
        }
    }

    let resolved = (|| {
        let global = crate::session::Config::load().ok()?;
        let overrides =
            crate::session::config::profile_config::load_profile_config(&profile).ok()?;
        Some(crate::session::config::profile_config::merge_configs(
            global, &overrides,
        ))
    })()
    .ok_or(())?;

    let resolved = std::sync::Arc::new(resolved);
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    // A concurrent resolver may have cached this identity against different file
    // stamps while this call was loading. Compare the stamps again now that the
    // lock is held: if the files moved, this snapshot is stale, so serve it to
    // this caller without displacing the newer entry.
    if config_stamps(&global_path, &profile_dir) != stamps {
        return Ok(resolved);
    }
    if let Some(existing) = cache.get(&key) {
        return Ok(existing.clone());
    }
    cache.retain(|(cached, _), _| cached != &identity);
    cache.insert(key, resolved.clone());
    Ok(resolved)
}

/// The config files ownership actually reads: the global config, the state file
/// and the profile override.
fn config_stamps(global_path: &std::path::Path, profile_dir: &std::path::Path) -> Vec<ConfigStamp> {
    vec![
        stamp(global_path),
        stamp(&crate::session::config::state_path().unwrap_or_default()),
        stamp(&profile_dir.join("config.toml")),
    ]
}

/// Whether an approved integration owns replies. Only a readable configuration
/// that leaves the name to the plugin grants them: with an unreadable profile a
/// same-name custom wrapper must keep its terminal approval keys.
fn configured_for(instance: &Instance, replies: bool) -> bool {
    eligible(instance)
        // The registry decides whether any plugin can want this session, so the
        // configuration is only read once one does.
        && super::registry().active().any(|plugin| {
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
fn active_launch(instance: &Instance) -> Option<&str> {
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

/// Whether the declaration that owns `tool` reads panes when it has no report,
/// which is what `detection.mode = "native_or_pane"` asks for.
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

/// Validate the current provider identity, publish its reply atomically, then send only declared keys.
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
    crate::tmux::Session::new(&instance.id, &instance.title)?.send_key_tokens(&tokens)
}

/// The choice a durable reply file already carries for this exact prompt.
///
/// The reply is written before the broker records the decision, so reading it
/// recovers the accepted choice when that record was lost across a restart.
pub(crate) fn published_reply_choice(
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
        // Older replies predate the nonce; their prompt id is all they carry.
        || (!reply.nonce.is_empty() && reply.nonce != prompt_nonce(snapshot, prompt))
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
mod tests {
    use super::*;

    /// What a name resolves to under remote exposure and, once it ends, on the same Daemon. The
    /// hold is named only when the name would then mean that agent.
    #[test]
    #[serial_test::serial]
    fn a_remote_hold_is_named_only_for_the_agent_the_name_means_without_it() {
        use super::super::registry::ValidationState;
        const DEV: bool = true;
        const LIVE: bool = false;
        // (dev, tool, command, alias)
        type Declared = (bool, &'static str, &'static str, &'static str);
        type Case = (
            &'static [Declared],
            &'static [&'static str],
            &'static str,
            Result<&'static str, Option<&'static str>>,
            Option<&'static str>,
        );
        const ONE_HELD: &[Declared] = &[(DEV, "zzone", "zzrun", "zzalias")];
        const HELD_NAME_IS_LIVE_COMMAND: &[Declared] =
            &[(DEV, "zzone", "zzrun", ""), (LIVE, "zztwo", "zzone", "")];
        const SAME_TOOL: &[Declared] =
            &[(LIVE, "zzone", "zzlive", ""), (DEV, "zzone", "zzheld", "")];
        // (plugins, custom agents, name, under exposure, without it); `Err(Some)` is a hold.
        let cases: &[Case] = &[
            (ONE_HELD, &[], "zzone", Err(Some("zzone")), Some("zzone")),
            (ONE_HELD, &[], "ZZONE", Err(Some("zzone")), Some("zzone")),
            (ONE_HELD, &[], "zzrun", Err(Some("zzone")), Some("zzone")),
            (ONE_HELD, &[], "zzalias", Err(Some("zzone")), Some("zzone")),
            (
                ONE_HELD,
                &[],
                "/opt/zzrun --flag",
                Err(Some("zzone")),
                Some("zzone"),
            ),
            (ONE_HELD, &[], "zznone", Err(None), None),
            // A custom agent owns the name, so the plugin's agent never runs.
            (ONE_HELD, &["zzone"], "zzrun", Err(None), None),
            // As does a built-in whose name the tool contains.
            (
                &[(DEV, "my-claude", "zzrun", "")],
                &[],
                "zzrun",
                Err(None),
                None,
            ),
            // A held tool's name is another tool's command, held or active.
            (
                &[(DEV, "zzone", "zzrun", ""), (DEV, "zztwo", "zzone", "")],
                &[],
                "zzone",
                Err(Some("zzone")),
                Some("zzone"),
            ),
            (
                HELD_NAME_IS_LIVE_COMMAND,
                &[],
                "zzone",
                Err(Some("zzone")),
                Some("zzone"),
            ),
            // An active tool's name is a held tool's command.
            (
                &[(LIVE, "zzone", "zzrun", ""), (DEV, "zztwo", "zzone", "")],
                &[],
                "zzone",
                Ok("zzone"),
                Some("zzone"),
            ),
            // One command shared by two held, one active and one held, two active and one held.
            (
                &[(DEV, "zzone", "zzrun", ""), (DEV, "zztwo", "zzrun", "")],
                &[],
                "zzrun",
                Err(None),
                None,
            ),
            (
                &[(LIVE, "zzone", "zzrun", ""), (DEV, "zztwo", "zzrun", "")],
                &[],
                "zzrun",
                Ok("zzone"),
                None,
            ),
            (
                &[
                    (LIVE, "zzone", "zzrun", ""),
                    (LIVE, "zztwo", "zzrun", ""),
                    (DEV, "zzthree", "zzrun", ""),
                ],
                &[],
                "zzrun",
                Err(None),
                None,
            ),
            // One command and another tool's alias.
            (
                &[
                    (DEV, "zzone", "zzrun", ""),
                    (DEV, "zztwo", "zzown", "zzrun"),
                ],
                &[],
                "zzrun",
                Err(None),
                None,
            ),
            // One tool declared twice: both drop out once both are active.
            (
                &[(DEV, "zzone", "zzrun", ""), (DEV, "zzone", "zzown", "")],
                &[],
                "zzone",
                Err(None),
                None,
            ),
            (SAME_TOOL, &[], "zzone", Ok("zzone"), None),
            (SAME_TOOL, &[], "zzheld", Err(None), None),
            // Without the hold the collision drops `zztwo`, which leaves an active agent.
            (
                &[
                    (LIVE, "zzone", "zzrun", ""),
                    (LIVE, "zztwo", "zzrun", ""),
                    (DEV, "zztwo", "zzheld", ""),
                ],
                &[],
                "zzrun",
                Err(None),
                Some("zzone"),
            ),
        ];
        for (plugins, custom, name, exposed, local) in cases {
            let plugins: Vec<_> = plugins
                .iter()
                .enumerate()
                .map(|(index, (dev, tool, command, alias))| {
                    let launch = if alias.is_empty() {
                        String::new()
                    } else {
                        format!("[agent_integrations.launch]\naliases = [\"{alias}\"]\n")
                    };
                    let manifest = format!(
                        "id = \"acme.zz{index}\"\nname = \"Z\"\nversion = \"0.1.0\"\n\
                         api_version = 21\n[[agent_integrations]]\ntool = \"{tool}\"\n\
                         command = \"{command}\"\n{launch}"
                    );
                    super::super::LoadedPlugin {
                        manifest: toml::from_str(&manifest).unwrap(),
                        enabled: true,
                        trust: aoe_plugin_api::TrustLevel::Community,
                        validation: if *dev {
                            ValidationState::Dev
                        } else {
                            ValidationState::Local
                        },
                        source: None,
                        dir: None,
                        manifest_hash: String::new(),
                        granted: true,
                    }
                })
                .collect();
            let tools: Vec<_> = plugins
                .iter()
                .map(|plugin| plugin.manifest.agent_integrations[0].tool.clone())
                .collect();
            let registry = super::super::PluginRegistry::from_test_plugins(plugins);
            let resolve = || resolve_declared_tool(&registry, name, custom.iter().copied());
            let case = format!("{name} among {tools:?}, custom {custom:?}");
            {
                let _remote = crate::plugin::RemoteExposureGuard::new();
                match (resolve(), exposed) {
                    (Err(Some(reason)), Err(Some(tool))) => assert!(
                        reason.starts_with(&format!("{tool} comes from dev plugin")),
                        "{case}: {reason}"
                    ),
                    (resolved, expected) => assert_eq!(
                        resolved.as_deref().map_err(Option::as_deref),
                        *expected,
                        "{case}"
                    ),
                }
            }
            assert_eq!(resolve().ok().as_deref(), *local, "{case}, not exposed");
        }
    }

    /// A reserved id installs only as a dev plugin, so its hold suggests no other install.
    #[test]
    fn remote_held_reason_offers_a_non_dev_install_only_outside_reserved_namespaces() {
        for (plugin, offered) in [("agent-of-empires.grok", false), ("acme.grok", true)] {
            let reason = remote_held_reason(&PluginAgent {
                plugin,
                tool: "grok",
                command: "grok",
                display_name: "Grok",
                icon: None,
            });
            assert!(reason.starts_with(&format!("grok comes from dev plugin {plugin}")));
            assert_eq!(reason.contains("without --dev"), offered, "{reason}");
        }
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

    fn pane_rule_plugins_for(
        tool: &str,
        declarations: &[(&str, &str)],
    ) -> Vec<super::super::LoadedPlugin> {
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
tool = "{tool}"
command = "{tool}"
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

    fn pane_rule_plugins(declarations: &[(&str, &str)]) -> Vec<super::super::LoadedPlugin> {
        pane_rule_plugins_for("helper", declarations)
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn opencode_declared_pane_rules_are_installed_for_the_builtin_tool() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _registry = super::super::install_test_registry(pane_rule_plugins_for(
            "opencode",
            &[(
                "agent-of-empires.opencode-test",
                "[agent_integrations.detection]\nmode = \"native_or_pane\"\n\
                 [[agent_integrations.detection.pane]]\nstatus = \"running\"\ncontains = \"esc to interrupt\"\n",
            )],
        ));
        let plan =
            crate::tmux::DetectionPlan::for_manifest("pane-rules-test", "opencode", "opencode")
                .expect("open code pane rules must be reachable after the core detector retires");
        let detection = plan.detect("esc to interrupt", &crate::tmux::Observation::new("", None));
        assert_eq!(detection.status, Some(crate::session::Status::Running));
        assert_eq!(
            crate::tmux::status_detection::detect_status_from_content_in(
                "pane-rules-test",
                "esc to interrupt",
                "opencode",
            ),
            crate::session::Status::Running
        );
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

    #[test]
    #[serial_test::serial(hook_base)]
    fn two_plugins_claiming_one_tool_publish_no_pane_rules() {
        let rules = |status: &str| {
            format!(
                "[agent_integrations.detection]\nmode = \"native_or_pane\"\n\
                 [[agent_integrations.detection.pane]]\nstatus = \"{status}\"\ncontains = \"working\"\n"
            )
        };
        // A claim without pane rules still makes the name ambiguous, so the other
        // provider's rules must not be published either.
        for (first, second) in [
            (rules("running"), rules("idle")),
            (rules("running"), String::new()),
            (String::new(), rules("running")),
        ] {
            let _registry = super::super::install_test_registry(pane_rule_plugins(&[
                ("acme.first", &first),
                ("acme.second", &second),
            ]));
            assert!(
                crate::tmux::DetectionPlan::for_manifest("pane-rules-test", "helper", "helper")
                    .is_none(),
                "an ambiguous declaration must not publish a pane verdict: {first:?} {second:?}"
            );
        }
    }

    /// A custom command under the declared name is a different program, so neither
    /// polling nor a one-shot capture reads it with the plugin's rules.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_custom_command_under_a_declared_name_keeps_its_own_detector() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        std::fs::write(
            crate::session::config::config_path().unwrap(),
            "[session]\ncustom_agents = { helper = \"my-helper\" }\n",
        )
        .unwrap();
        let _registry = super::super::install_test_registry(pane_rule_plugins(&[(
            "acme.panes",
            "[agent_integrations.detection]\nmode = \"native_or_pane\"\n\
             [[agent_integrations.detection.pane]]\nstatus = \"waiting\"\ncontains = \"proceed?\"\n",
        )]));
        assert!(
            super::profile_launches_own_command("pane-rules-test", "helper"),
            "the isolated configuration names a custom helper"
        );
        assert!(
            crate::tmux::DetectionPlan::for_manifest("pane-rules-test", "helper", "helper")
                .is_none(),
            "a custom command of that name is not the program the declaration describes"
        );
        assert_eq!(
            crate::tmux::detect_status_from_content_in("pane-rules-test", "proceed?", "helper"),
            crate::session::Status::Idle,
            "a one-shot capture leaves the custom program's screen alone"
        );

        // An override wraps the declared program rather than replacing it, and
        // `custom_ownership` still grants the plugin status for the session, so the
        // declaration keeps reading the pane.
        std::fs::write(
            crate::session::config::config_path().unwrap(),
            "[session]\nagent_command_override = { helper = \"nono run -- helper\" }\n",
        )
        .unwrap();
        assert!(
            !super::profile_launches_own_command("pane-rules-test", "helper"),
            "an override of the declared command is not a different program"
        );
        assert!(
            crate::tmux::DetectionPlan::for_manifest("pane-rules-test", "helper", "helper")
                .is_some(),
            "a wrapped helper still reads the declaration's rules"
        );
        assert_eq!(
            crate::tmux::detect_status_from_content_in("pane-rules-test", "proceed?", "helper"),
            crate::session::Status::Waiting,
            "a wrapped helper's pane still reports through the declared rules"
        );
    }

    #[test]
    fn an_extension_sidecar_declaration_reads_the_hook_sidecar() {
        declared_extension_sidecar("pane_scoped", "pane_scoped")
            .with_definition(|definition| {
                let capture = definition.session_support.unwrap().capture.unwrap();
                assert_eq!(
                    capture.backend,
                    crate::agents::SessionCaptureBackend::ExtensionSidecar
                );
                for context in [
                    crate::agents::SessionCaptureContext::PaneScoped,
                    crate::agents::SessionCaptureContext::Unsupported,
                ] {
                    assert!(
                        capture.reads_hook_sidecar(context),
                        "the extension's sidecar is the only source in {context:?}"
                    );
                }
                assert_eq!(
                    capture.backend.identity_publisher(),
                    Some(crate::agents::SessionIdentityPublisher::Extension)
                );
            })
            .unwrap();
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
    fn known_keys_stay_deduplicated_at_capacity() {
        let mut seen = std::collections::HashSet::new();
        assert!(first_sighting(&mut seen, "a", 2));
        assert!(first_sighting(&mut seen, "b", 2));
        assert!(!first_sighting(&mut seen, "a", 2));
        assert!(!first_sighting(&mut seen, "b", 2));
        assert_eq!(seen.len(), 2);
        assert!(first_sighting(&mut seen, "c", 2));
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn borrowed_definition_preserves_generic_omp_contract() {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.capture"
name = "Capture"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "example-helper"
command = "TOKEN=local example-helper --flag"
[agent_integrations.launch]
oneshot_flag = "-p"
model_flag = "--model"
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
        let agent = declared_agent(registry.clone(), "example-helper", std::iter::empty()).unwrap();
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
    #[test]
    fn declared_shell_tail_is_not_a_oneshot_candidate() {
        let manifest: aoe_plugin_api::PluginManifest = toml::from_str(
            r#"
id = "acme.tail"
name = "Tail"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "tail-helper"
command = "tail-helper | tee /tmp/tail-helper.log"
[agent_integrations.launch]
oneshot_flag = "-p"
"#,
        )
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
        let agent = declared_agent(registry, "tail-helper", std::iter::empty()).unwrap();
        assert!(
            crate::session::smart_rename::OneshotAgent::Declared(agent)
                .argv("hello", None)
                .is_none(),
            "a piped launch must not receive the oneshot flags"
        );
        assert_eq!(
            crate::session::smart_rename::check_eligible_with_declarations(
                true,
                true,
                true,
                "New session",
                "tail-helper",
                "",
                false,
                "tail-helper | tee /tmp/tail-helper.log",
                &crate::session::config::SessionConfig::default(),
            )
            .err(),
            Some(crate::session::smart_rename::SkipReason::NoOneshot)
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
        let reserved = aoe_plugin_api::PluginId::new(plugin_id.to_owned())
            .unwrap()
            .is_reserved_namespace();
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
                        env_policy: None,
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
    #[serial_test::serial]
    fn api21_generic_capture_stops_when_plugin_is_disabled_without_removing_omp() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let manifest = r#"
id = "acme.capture"
name = "Capture"
version = "1.0.0"
api_version = 21
[[agent_integrations]]
tool = "example-helper"
command = "TOKEN=local example-helper"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "unsupported"
"#;
        let dir = super::super::plugins_dir().unwrap().join("acme.capture");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.capture".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        super::super::reload_registry();
        let mut instance = Instance::new("capture", temp.path().to_str().unwrap());
        instance.tool = "example-helper".into();
        instance.command = "TOKEN=local example-helper".into();
        assert!(instance.supports_native_resume());
        crate::session::update_config(|config| {
            config.plugins.get_mut("acme.capture").unwrap().enabled = false;
        })
        .unwrap();
        super::super::reload_registry();
        assert!(!instance.supports_native_resume());
        let omp = crate::agents::get_agent("omp").expect("built-in OMP remains available");
        assert_eq!(
            omp.session_support.unwrap().capture.unwrap().backend,
            crate::agents::SessionCaptureBackend::Omp
        );
        assert_eq!(
            (omp.detect_status)("plain command output"),
            crate::session::Status::Idle
        );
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

    /// A configured custom agent names its own program, so the same name must not
    /// resolve a declaration's launch or reply contract. The declared tool keeps it.
    #[test]
    #[serial_test::serial]
    fn a_configured_custom_name_gets_no_plugin_declarations() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.wrapped-provider", "wrapped-tool");
        super::super::reload_registry();

        let instance = || {
            let mut instance = Instance::new("custom-name", temp.path().to_str().unwrap());
            instance.tool = "wrapped-tool".into();
            instance
        };

        // The declared tool resolves the approved declaration.
        assert!(instance().declared_agent().is_some());

        // A configured custom agent of the same name does not.
        crate::session::update_config(|config| {
            config.session.custom_agents.insert(
                "wrapped-tool".into(),
                "/opt/wrappers/wrapped --serve".into(),
            );
        })
        .unwrap();
        assert!(instance().declared_agent().is_none());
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

    /// Two approved providers make the own-name claim ambiguous. A readable
    /// custom selection still owns its program, so ambiguity must not hand it to
    /// the plugins and report `Unknown` over the wrapper's pane rules.
    #[test]
    #[serial_test::serial(hook_base)]
    fn an_ambiguous_claim_does_not_take_a_configured_custom_program() {
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("custom-ambiguous");
        install_test_integration("acme.ambiguous-one", "shadow-agent");
        install_test_integration("acme.ambiguous-two", "shadow-agent");
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("shadow-agent".into(), "/opt/custom/shadow --serve".into());
        })
        .unwrap();
        let registry = super::super::reload_registry();
        assert!(
            provider(&registry, "shadow-agent").is_err(),
            "the fixture must present an ambiguous claim"
        );

        let mut instance = Instance::new("custom-ambiguous", "/tmp");
        instance.tool = "shadow-agent".into();
        instance.source_profile = "custom-ambiguous".into();
        instance.status = crate::session::Status::Running;

        assert_eq!(
            custom_ownership(&instance, "shadow-agent"),
            CustomOwnership::Custom
        );
        assert_eq!(owned_status(&instance, false), None);
        assert!(!owns_status(&instance, "shadow-agent", instance.status));
        assert!(!replies_configured(&instance));

        // An ambiguity on the detection alias alone leaves a readable wrapper
        // its pane rules too, rather than reading as plugin-owned `Unknown`.
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("alias-shadow".into(), "/opt/custom/shadow --serve".into());
        })
        .unwrap();
        let mut wrapper = Instance::new("custom-alias-ambiguous", "/tmp");
        wrapper.tool = "alias-shadow".into();
        wrapper.detect_as = "shadow-agent".into();
        wrapper.source_profile = "custom-ambiguous".into();
        wrapper.status = crate::session::Status::Running;
        assert_eq!(
            custom_ownership(&wrapper, "alias-shadow"),
            CustomOwnership::Custom
        );
        assert_eq!(owned_status(&wrapper, false), None);
        assert!(!owns_status(&wrapper, "shadow-agent", wrapper.status));
    }

    /// Repo config cannot select a custom command, so a malformed one must not
    /// move a proven decision: the user's own configuration keeps deciding
    /// whether the plugin or a custom program owns the name.
    #[test]
    #[serial_test::serial]
    fn a_broken_repo_config_leaves_ownership_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let project = temp.path().join("repo");
        std::fs::create_dir_all(project.join(".agent-of-empires")).unwrap();
        std::fs::write(project.join(".agent-of-empires/config.toml"), "[session\n").unwrap();

        let mut instance = Instance::new("repo-config", project.to_str().unwrap());
        instance.tool = "shadow-agent".into();
        instance.source_profile = "repo-config".into();

        assert_eq!(
            custom_ownership(&instance, "shadow-agent"),
            CustomOwnership::Plugin
        );

        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("shadow-agent".into(), "/opt/custom/shadow --serve".into());
        })
        .unwrap();
        assert_eq!(
            custom_ownership(&instance, "shadow-agent"),
            CustomOwnership::Custom
        );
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

    /// A configured wrapper is its own program, but a session detected as
    /// another provider still reads that provider's report. Only the own-name
    /// declaration collision voids the claim.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_configured_wrapper_keeps_its_detected_provider_report() {
        let (_base, _, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take("custom-alias");
        let mut config = crate::session::Config::default();
        config
            .session
            .agent_detect_as
            .insert("my-acme".into(), "acme".into());
        crate::tmux::status_rules::install_from_config("custom-alias", &config);
        crate::session::update_config(|config| {
            config
                .session
                .custom_agents
                .insert("my-acme".into(), "/opt/wrappers/my-acme --serve".into());
        })
        .unwrap();
        install_test_integration("acme.provider", "acme");
        super::super::reload_registry();

        let mut instance = Instance::new("custom-alias-report", "/tmp");
        instance.tool = "my-acme".into();
        instance.source_profile = "custom-alias".into();
        instance.status = crate::session::Status::Running;
        let dir = dir_guard::open_instance_dir(&instance.id).unwrap();
        let mut report = snapshot();
        report.instance_id = instance.id.clone();
        dir_guard::write_atomic(
            dir.as_fd(),
            "integration-acme.provider.json",
            &serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Waiting, true))
        );
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn unreadable_config_keeps_an_alias_claim_owned() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        // The app-dir guard owns HOME/XDG for the whole test, so the malformed
        // write and the assertion both target the isolated directory.
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.alias-unreadable", "alias-only");
        super::super::reload_registry();
        // A malformed global config makes every effective read fail.
        std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();

        let mut instance = Instance::new("unreadable-alias", "/tmp");
        instance.tool = "own-name".into();
        instance.detect_as = "alias-only".into();
        instance.status = crate::session::Status::Running;

        // The provider claim is real, so the session stays owned and Unknown
        // instead of falling through to pane detection.
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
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
    fn consent_lines_disclose_each_declared_pane_rule() {
        use aoe_plugin_api::agent_integration::{
            AgentDetectionDeclaration, AgentDetectionMode, AgentPaneRuleDeclaration,
        };
        let integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            detection: Some(AgentDetectionDeclaration {
                mode: AgentDetectionMode::NativeOrPane,
                pane: Some(vec![
                    AgentPaneRuleDeclaration {
                        status: AgentIntegrationStatus::Running,
                        contains: Some("Working".into()),
                        regex: None,
                    },
                    AgentPaneRuleDeclaration {
                        status: AgentIntegrationStatus::Waiting,
                        contains: None,
                        regex: Some("^proceed\\?$".into()),
                    },
                ]),
            }),
            ..Default::default()
        };
        let lines = consent_lines("acme.helper", &integration);
        // A rule can pin a status, so the prompt names each one instead of a count.
        for expected in [
            "detection: NativeOrPane",
            "pane rule: running when it matches contains \"Working\"",
            "pane rule: waiting when it matches regex ^proceed\\?$",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "{expected}: {lines:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn a_plugin_whose_hooks_set_status_shows_its_own_idle_and_unknown() {
        use crate::cli::runtime_read::dto::{SessionRead, WireStatus};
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
            (
                inst.shown_status(),
                SessionRead::from_instance(&inst).status,
            )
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
            let (shown_status, wire) = shown(tool, view, status);
            assert_eq!(shown_status, want, "{tool} {view:?} {status:?}");
            assert_eq!(
                wire,
                WireStatus::from(want),
                "{tool} {view:?} {status:?} wire"
            );
        }

        crate::session::update_config(|config| config.session.agent_hooks = false).unwrap();
        let (shown_status, wire) = shown("hook-status", Terminal, Status::Idle);
        assert_eq!(shown_status, Status::Running, "agent hooks off");
        assert_eq!(wire, WireStatus::Running, "agent hooks off wire");

        std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();
        let (shown_status, wire) = shown("hook-status", Terminal, Status::Idle);
        assert_eq!(shown_status, Status::Running, "unreadable config");
        assert_eq!(wire, WireStatus::Running, "unreadable config wire");
    }

    /// An own-name claim with an unreadable config is owned but unavailable, so Clients keep
    /// seeing Unknown rather than the detector-less Running fallback.
    #[test]
    #[serial_test::serial(hook_base)]
    fn unreadable_config_keeps_an_own_name_claim_unknown_for_clients() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        install_test_integration("acme.own-unreadable", "own-unreadable");
        super::super::reload_registry();
        std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();

        let mut instance = Instance::new("unreadable-own", "/tmp");
        instance.tool = "own-unreadable".into();
        instance.status = crate::session::Status::Unknown;
        assert_eq!(
            owned_status(&instance, false),
            Some((crate::session::Status::Unknown, false))
        );
        assert_eq!(instance.shown_status(), crate::session::Status::Unknown);
    }

    /// A metadata-only change (`chmod`) must invalidate a warm entry for a
    /// non-root user: content, mtime and size are unchanged, but a fresh read
    /// now fails, so ownership must stop granting the cached answer.
    #[test]
    #[serial_test::serial]
    fn a_metadata_only_config_change_invalidates_the_cache() {
        use std::os::unix::fs::PermissionsExt as _;

        /// Restore the original mode even if an assertion panics.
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

        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let path = crate::session::config::config_path().unwrap();
        std::fs::write(&path, "[session]\ncustom_agents = { wrapped = \"true\" }\n").unwrap();
        let mut instance = Instance::new("metadata-invalidation", "/tmp");
        instance.tool = "wrapped".into();
        instance.status = crate::session::Status::Running;
        // Warm the cache: the readable config selects a custom command, which
        // means a plugin must NOT claim the session.
        assert_eq!(
            custom_ownership(&instance, "wrapped"),
            CustomOwnership::Custom
        );

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let readable = stamp(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore { path: &path, mode };
        // The stamp must move on mode alone, which is what invalidates the entry.
        let unreadable = stamp(&path);
        assert_ne!(
            readable, unreadable,
            "the stamp must move on a metadata-only change"
        );
        let after = custom_ownership(&instance, "wrapped");

        if nix::unistd::geteuid().is_root() {
            // Root reads a mode-000 file, so the loaded value is legitimately
            // unchanged; only the stamp guarantee applies here.
            assert_eq!(after, CustomOwnership::Custom);
            return;
        }
        assert_eq!(
            after,
            CustomOwnership::Unavailable,
            "a metadata-only change must invalidate the warm entry, not preserve its grant"
        );
        drop(_restore);
        // Restored readability resumes the same answer.
        assert_eq!(
            custom_ownership(&instance, "wrapped"),
            CustomOwnership::Custom
        );
    }

    /// A warm `Absent` profile override must not survive its directory becoming
    /// unsearchable: the reader then rejects the path, so absence cannot share
    /// the key that keeps the cached grant.
    #[test]
    #[serial_test::serial]
    fn an_unreadable_profile_directory_invalidates_a_warm_absent_entry() {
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

        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let mut instance = Instance::new("unreadable-profile", "/tmp");
        instance.tool = "wrapped".into();
        instance.status = crate::session::Status::Running;
        let profile_dir =
            crate::session::get_profile_dir_path(&instance.effective_profile()).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();
        let config = profile_dir.join("config.toml");
        assert!(!config.exists());
        // Warm the cache with no profile override present at all.
        assert_eq!(
            custom_ownership(&instance, "wrapped"),
            CustomOwnership::Plugin
        );

        let mode = std::fs::metadata(&profile_dir)
            .unwrap()
            .permissions()
            .mode();
        let absent = stamp(&config);
        std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore {
            path: &profile_dir,
            mode,
        };

        // Root reads through the mode, so every assertion below is non-root only.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        assert_ne!(
            absent,
            stamp(&config),
            "a denied directory must not stamp as an absent file"
        );
        assert_eq!(
            custom_ownership(&instance, "wrapped"),
            CustomOwnership::Unavailable,
            "the cached grant must not outlive an unreadable configuration"
        );
    }

    #[test]
    #[serial_test::serial]
    fn bundled_fallback_gates_only_its_own_tool_name() {
        let temp = tempfile::tempdir().unwrap();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path()),
            ("XDG_CONFIG_HOME", temp.path()),
            ("USERPROFILE", temp.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let manifest = r#"
id = "acme.name-contains-omp"
name = "Name contains omp"
version = "1.0.0"
api_version = 20
[[agent_integrations]]
tool = "prompt-helper"
command = "prompt-helper"

[[agent_integrations]]
tool = "omp"
command = "acme-omp-shim"
"#;
        let dir = super::super::plugins_dir()
            .unwrap()
            .join("acme.name-contains-omp");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.name-contains-omp".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let registry = super::super::reload_registry();

        // An unrelated tool whose name merely contains `omp` keeps its own declaration.
        assert!(declared_agent(registry.clone(), "prompt-helper", std::iter::empty()).is_some());
        let cataloged = catalog(&registry, std::iter::empty(), std::iter::empty());
        assert!(
            cataloged.iter().any(|agent| agent.tool == "prompt-helper"),
            "catalog must keep a declaration whose name only contains the fallback name: {cataloged:?}"
        );
        // An API 20 `omp` entry cannot replace the bundled contract: it stays out
        // of the catalog and declaration lookup keeps `omp` on the fallback.
        assert!(
            !cataloged.iter().any(|agent| agent.tool == "omp"),
            "an API 20 omp entry must not replace the bundled contract: {cataloged:?}"
        );
        assert!(declared_agent(registry, "omp", std::iter::empty()).is_none());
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
    fn a_pane_approval_takes_one_decision_and_delivers_its_wake_key() {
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

        let reply_path = _hook_tmp
            .path()
            .join("aoe-hooks")
            .join(&instance.id)
            .join("integration-acme.integration-reply.reply.json");

        // Count the wakes, so each answer is credited only with its own.
        let wait_for_wakes = |wanted: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut pane = String::new();
            while std::time::Instant::now() < deadline {
                pane = tmux.capture_pane(20).unwrap();
                if pane.matches("^[[24~").count() >= wanted {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            pane
        };

        // The Daemon publishes this prompt under a nonce and answers it itself, so a
        // Client that never read the file settles it.
        let approvals = crate::server::api::PaneApprovals::default();
        let published = crate::server::api::pane_published_approval(&instance, &approvals)
            .expect("a pane prompt is published on the row");
        assert_eq!(published.tool_name, "Run command?");
        assert!(!published.choice, "the plugin's keys are allow and deny");
        assert_eq!(
            published.nonce,
            prompt_nonce(&current, current.prompt.as_ref().unwrap())
        );

        assert!(matches!(
            crate::server::api::pane_answer(
                &instance,
                &approvals,
                &published.nonce,
                crate::acp::protocol::ApprovalDecisionWire::Deny,
                None,
            ),
            crate::server::api::PaneAnswer::Answered
        ));
        let reply_meta = std::fs::metadata(&reply_path).unwrap();
        assert_eq!(reply_meta.mode() & 0o7777, 0o600);
        let reply: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
        assert_eq!(reply["prompt_id"], "approval");
        assert_eq!(reply["instance_id"], instance.id);
        assert_eq!(reply["response"]["choice"], "deny");
        let pane = wait_for_wakes(1);
        assert_eq!(
            pane.matches("^[[24~").count(),
            1,
            "the answer delivers its declared F12, got {pane:?}"
        );

        // A second Client still holding the nonce cannot replace the decision the
        // provider is about to read, and is told which one it lost to.
        assert!(matches!(
            crate::server::api::pane_answer(
                &instance,
                &approvals,
                &published.nonce,
                crate::acp::protocol::ApprovalDecisionWire::Allow,
                None,
            ),
            crate::server::api::PaneAnswer::Refused(message)
                if message.contains("already answered deny")
        ));
        let reply: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
        assert_eq!(
            reply["response"]["choice"], "deny",
            "the refused answer writes nothing"
        );
        assert_eq!(
            tmux.capture_pane(20).unwrap().matches("^[[24~").count(),
            1,
            "the refused answer wakes nothing"
        );
        assert!(
            crate::server::api::pane_published_approval(&instance, &approvals).is_none(),
            "the row stops publishing an answered prompt"
        );

        // The same decision again after a confirmed wake is idempotent success: it
        // does not send the key a second time.
        assert!(matches!(
            crate::server::api::pane_answer(
                &instance,
                &approvals,
                &published.nonce,
                crate::acp::protocol::ApprovalDecisionWire::Deny,
                None,
            ),
            crate::server::api::PaneAnswer::Answered
        ));
        assert_eq!(
            tmux.capture_pane(20).unwrap().matches("^[[24~").count(),
            1,
            "an already-woken answer does not wake the pane again"
        );

        // A pane that is gone cannot be woken. A restarted broker recovers the durable
        // reply, sees the wake was never confirmed, and reports the failed wake rather
        // than a settled prompt the provider may still be waiting on.
        let restarted = crate::server::api::PaneApprovals::default();
        let _ = tmux.kill();
        assert!(matches!(
            crate::server::api::pane_answer(
                &instance,
                &restarted,
                &published.nonce,
                crate::acp::protocol::ApprovalDecisionWire::Deny,
                None,
            ),
            crate::server::api::PaneAnswer::WakeFailed(_)
        ));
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
    fn display_command_escapes_controls_and_bidi() {
        assert_eq!(
            display_command("session-helper --flag"),
            "session-helper --flag"
        );
        assert_eq!(display_command("x\u{1b}[2Jtail"), "x\\u{1b}[2Jtail");
        // Bidi controls are escaped too, not just Cc controls.
        assert_eq!(display_command("x\u{202e}tail"), "x\\u{202e}tail");
        // Any Unicode Format character, including tag characters, is escaped.
        assert_eq!(display_command("x\u{E0001}tail"), "x\\u{e0001}tail");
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
        let lines = consent_lines("acme.helper", &integration).join("\n");
        assert!(!lines.contains('\u{202e}') && !lines.contains('\u{1b}'));
        assert!(lines.contains("\\u{202e}") && lines.contains("\\u{1b}"));
    }

    /// #6062 applies `launch.env` at launch, so the prompt has to show that map.
    #[test]
    fn consent_lines_disclose_the_launch_environment() {
        use aoe_plugin_api::agent_integration::AgentLaunchDeclaration;
        let mut integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            launch: Some(AgentLaunchDeclaration::default()),
            ..Default::default()
        };
        let without = consent_lines("acme.helper", &integration).join("\n");
        assert!(!without.contains("launch environment"), "{without}");

        integration.launch.as_mut().unwrap().env = [
            ("EXAMPLE_ID".to_string(), "{instance_id}\u{1b}".to_string()),
            ("EXAMPLE_STATE".to_string(), "{home}/.example".to_string()),
        ]
        .into_iter()
        .collect();
        let lines = consent_lines("acme.helper", &integration).join("\n");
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
        let lines = consent_lines("acme.helper", &integration).join("\n");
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
        let lines = consent_lines("acme.helper", &integration).join("\n");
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
                id: "helper-acp".into(),
                aliases: vec!["helper-cli".into()],
                display_name: "Helper\u{202e}".into(),
                proxy: AcpProxy {
                    command: "bin/pro\u{1b}xy".into(),
                    protocol_version: 1,
                    primitive_schema_version: 3,
                },
                adapter: Some(AcpAdapter {
                    upstream_package: "@acme/helper-acp".into(),
                    upstream_pin: "2.1.0".into(),
                    package_dir: "adapter".into(),
                    binary: None,
                }),
                adapter_args: vec!["--stdio".into(), "a\u{1b}b".into(), "c d".into()],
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
                },
                failure_policy: AcpFailurePolicy::Refuse,
            }),
            ..Default::default()
        };
        let lines = consent_lines("acme.helper", &integration).join("\n");
        for expected in [
            "Provides ACP agent helper-acp (Helper\\u{202e}) through proxy bin/pro\\u{1b}xy",
            "ACP aliases: helper-cli",
            "ACP adapter arguments: --stdio 'a\\u{1b}b' 'c d'",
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
        let plain = AgentIntegrationContribution {
            acp: None,
            ..integration
        };
        assert!(!consent_lines("acme.helper", &plain)
            .join("\n")
            .contains("ACP"));
    }

    /// A delay-only declaration change re-prompts for consent, so the prompt
    /// must show the pause the user is approving.
    #[test]
    fn consent_lines_disclose_the_enter_delay() {
        use aoe_plugin_api::agent_integration::AgentLaunchDeclaration;
        let integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            launch: Some(AgentLaunchDeclaration {
                send_keys_enter_delay_ms: Some(150),
                ..Default::default()
            }),
            ..Default::default()
        };
        let lines = consent_lines("acme.helper", &integration);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("enter delay: 150 ms")),
            "{lines:?}"
        );
    }

    /// A marker-only declaration change re-prompts for consent, so the prompt
    /// must show the screen text the user is approving.
    #[test]
    fn consent_lines_disclose_marker_text() {
        use aoe_plugin_api::agent_integration::AgentLaunchDeclaration;
        let integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            launch: Some(AgentLaunchDeclaration {
                ready_markers: vec!["ask anything".into()],
                blocked_markers: vec!["reached the limit".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let lines = consent_lines("acme.helper", &integration);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("ready markers: ask anything")),
            "{lines:?}"
        );
        // A blocked list decides when the host refuses to type, so the install
        // prompt has to disclose it the same way.
        assert!(
            lines
                .iter()
                .any(|line| line.contains("blocked markers: reached the limit")),
            "{lines:?}"
        );
    }

    /// A profile-only update re-prompts for consent, so the prompt must show the fields.
    #[test]
    fn consent_lines_disclose_the_declared_profile() {
        let mut integration = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            ..Default::default()
        };
        let without = consent_lines("acme.helper", &integration);
        assert!(!without.iter().any(|line| line.contains("profile")));

        integration.profile = Some(AgentProfileDeclaration {
            todos: true,
            skills: true,
            subagent_tool_names: vec!["Task".into()],
            memory_path_regex: Some(r"/memory/.*\.md$".into()),
            free_text_options: Some(
                aoe_plugin_api::agent_integration::AgentFreeTextOptionsDeclaration {
                    selected: ">".into(),
                    labels: vec!["No, and tell me".into(), r#"Say "stop""#.into()],
                },
            ),
            ..Default::default()
        });
        let lines = consent_lines("acme.helper", &integration);
        for expected in [
            "  profile: todos, skills",
            "    subagent tools: Task",
            "    memory path regex (runs in the browser):",
            r#"    free-text options (highlighted by ">"): "No, and tell me", "Say \"stop\"""#,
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
            consent_lines(id, entry)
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
        assert!(consent_lines("acme.x", &named)
            .iter()
            .any(|line| line == "  display name: Z\\u{1b}eta"));
    }

    #[test]
    fn consent_text_changes_with_adapter_directory_and_binary_metadata() {
        use aoe_plugin_api::agent_integration::{AcpAdapter, AcpAdapterBinary, AcpProxy};
        let build = |dir: &str, asset: &str, digests: AcpDigestSource| {
            let integration = AgentIntegrationContribution {
                tool: "helper".into(),
                acp: Some(AcpDeclaration {
                    id: "helper-acp".into(),
                    aliases: Vec::new(),
                    display_name: "Helper".into(),
                    proxy: AcpProxy {
                        command: "bin/proxy".into(),
                        protocol_version: 1,
                        primitive_schema_version: 3,
                    },
                    adapter: Some(AcpAdapter {
                        upstream_package: "@acme/helper-acp".into(),
                        upstream_pin: "2.1.0".into(),
                        package_dir: dir.into(),
                        binary: Some(AcpAdapterBinary {
                            assets: [("aarch64-apple-darwin".to_string(), asset.to_string())]
                                .into(),
                            digests,
                        }),
                    }),
                    adapter_args: Vec::new(),
                    env: Default::default(),
                    compat: None,
                    profile: Default::default(),
                    failure_policy: AcpFailurePolicy::Refuse,
                }),
                ..Default::default()
            };
            consent_lines("acme.helper", &integration)
        };
        let base = build("adapter", "helper-darwin", AcpDigestSource::Sha256Asset);
        assert!(base.contains(&"    ACP adapter directory: adapter".to_string()));
        assert!(base.contains(
            &"    ACP adapter binaries: aarch64-apple-darwin = helper-darwin; digests from sha256 asset"
                .to_string()
        ));
        for changed in [
            build("other", "helper-darwin", AcpDigestSource::Sha256Asset),
            build("adapter", "helper-mac", AcpDigestSource::Sha256Asset),
            build("adapter", "helper-darwin", AcpDigestSource::ReleaseApi),
        ] {
            assert_ne!(base, changed);
        }
    }

    #[test]
    fn consent_names_a_replaced_bundled_agent_for_an_acp_takeover() {
        use aoe_plugin_api::agent_integration::{AcpProxy, AgentLaunchDeclaration};
        let acp = |tool: &str, launch: bool| AgentIntegrationContribution {
            tool: tool.into(),
            command: launch.then(|| format!("{tool}-next")),
            launch: launch.then(AgentLaunchDeclaration::default),
            acp: Some(AcpDeclaration {
                id: tool.into(),
                aliases: Vec::new(),
                display_name: tool.into(),
                proxy: AcpProxy {
                    command: "bin/proxy".into(),
                    protocol_version: 1,
                    primitive_schema_version: 3,
                },
                adapter: None,
                adapter_args: Vec::new(),
                env: Default::default(),
                compat: None,
                profile: Default::default(),
                failure_policy: AcpFailurePolicy::Refuse,
            }),
            ..Default::default()
        };
        let count = |id: &str, entry: &AgentIntegrationContribution| {
            consent_lines(id, entry)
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
        assert!(!consent_lines("aoe.x", &renamed)
            .iter()
            .any(|line| line.contains("kept from the bundled adapter")));

        // A takeover with no env table keeps the bundled adapter's, and says so.
        let inherited = |id: &str, tool: &str| {
            consent_lines(id, &acp(tool, false))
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
    fn malformed_prompt_is_dropped_without_discarding_status() {
        let mut report = snapshot();
        report.prompt = Some(AgentIntegrationPrompt::Question {
            id: "ask".into(),
            title: "Pick".into(),
            questions: vec![
                AgentIntegrationQuestion {
                    id: "db".into(),
                    question: "Database?".into(),
                    multi: false,
                    recommended: Some(0),
                    options: vec![AgentIntegrationOption {
                        label: "SQLite".into(),
                        description: None,
                    }],
                },
                AgentIntegrationQuestion {
                    id: "db".into(),
                    question: "Duplicate id".into(),
                    multi: false,
                    recommended: None,
                    options: Vec::new(),
                },
            ],
        });
        assert!(validate_report(&report, "host-test").is_ok());
        sanitize_prompt(&mut report);
        assert_eq!(report.status, AgentIntegrationStatus::Waiting);
        assert!(report.prompt.is_none());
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
    fn provider_status_maps_to_terminal_status_and_preserves_ownership_without_report() {
        for (provider, expected) in [
            (
                AgentIntegrationStatus::Running,
                crate::session::Status::Running,
            ),
            (
                AgentIntegrationStatus::Waiting,
                crate::session::Status::Waiting,
            ),
            (AgentIntegrationStatus::Idle, crate::session::Status::Idle),
            (AgentIntegrationStatus::Error, crate::session::Status::Error),
        ] {
            assert_eq!(session_status(provider), expected);
            assert_eq!(
                session_status_override(true, false, Some(provider)),
                Some(expected)
            );
        }
        assert_eq!(session_status_override(false, false, None), None);
        assert_eq!(
            session_status_override(true, false, None),
            Some(crate::session::Status::Unknown)
        );
        assert_eq!(
            session_status_override(true, true, Some(AgentIntegrationStatus::Running)),
            Some(crate::session::Status::Error)
        );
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

    #[test]
    fn a_sandboxed_session_is_eligible_for_provider_status() {
        let mut instance = Instance::new("sandbox-eligible", "/tmp");
        instance.status = crate::session::Status::Running;
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "test-container".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert!(
            eligible(&instance),
            "a sandboxed session publishes through its bind-mounted hook directory"
        );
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

    /// An operator has to tell "the provider has not reported yet" apart from
    /// "its report stopped describing the session" and from "its report is not
    /// trustworthy", because each has a different fix.
    #[test]
    #[serial_test::serial(hook_base)]
    fn unusable_reports_keep_missing_stale_and_rejected_apart() {
        let (_guard, base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let plugin = report_plugin();
        let dir = dir_guard::open_instance_dir("host-test").unwrap();
        let leaf = format!("integration-{}.json", plugin.id());
        let write = |report: &AgentIntegrationSnapshot| {
            dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(report).unwrap())
                .unwrap();
        };
        assert!(matches!(
            read_report("host-test", "omp", &plugin, false, None).unwrap(),
            ReportRead::Absent
        ));

        let mut foreign_owner = snapshot();
        foreign_owner.instance_id = "another-session".into();
        write(&foreign_owner);
        let failure = report_failure("omp", &plugin);
        assert_eq!(failure.kind, ReportFailureKind::Rejected);
        assert!(failure.detail.contains("identity mismatch"), "{failure}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = base.join("host-test").join(&leaf);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let failure = report_failure("omp", &plugin);
            assert_eq!(failure.kind, ReportFailureKind::Rejected);
            assert!(failure.detail.contains("mode 0600"), "{failure}");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        write(&snapshot());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(base.join("host-test").join(&leaf))
            .unwrap();
        file.set_modified(SystemTime::now() - REPORT_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        let failure = report_failure("omp", &plugin);
        assert_eq!(failure.kind, ReportFailureKind::Stale);
        assert!(failure.detail.contains("expired"), "{failure}");

        let mut dead_writer = snapshot();
        dead_writer.writer_pid = 2_000_000_000;
        write(&dead_writer);
        let failure = report_failure("omp", &plugin);
        assert_eq!(failure.kind, ReportFailureKind::Stale);
        assert!(failure.detail.contains("writer exited"), "{failure}");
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

    /// A malformed report keeps the serde cause, so the log names what is wrong
    /// with the file rather than only that it was refused.
    #[test]
    #[serial_test::serial(hook_base)]
    fn a_malformed_report_keeps_its_cause() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let plugin = report_plugin();
        let dir = dir_guard::open_instance_dir("host-test").unwrap();
        let leaf = format!("integration-{}.json", plugin.id());
        dir_guard::write_atomic(dir.as_fd(), &leaf, b"{").unwrap();
        let failure = report_failure("omp", &plugin);
        assert_eq!(failure.kind, ReportFailureKind::Rejected);
        assert!(
            failure.detail.contains("invalid integration report"),
            "{failure}"
        );
        assert!(
            failure.detail.split_once(": ").is_some(),
            "the chain is kept, not only the outer context: {failure}"
        );
    }

    /// The version decision comes from the report the running provider wrote,
    /// never from whatever binary happens to be on `PATH`.
    #[test]
    #[serial_test::serial(hook_base)]
    fn provider_compatibility_reads_the_report_not_the_path_executable() {
        let (_guard, _base, tmp) = crate::hooks::test_support::BaseGuard::ready();
        let bin = tmp.path().join("path-bin");
        std::fs::create_dir_all(&bin).unwrap();
        for tool in ["omp", "freebuf"] {
            let executable = bin.join(tool);
            std::fs::write(&executable, "#!/bin/sh\necho 2.0.0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let plugin = report_plugin();
        let dir = dir_guard::open_instance_dir("host-test").unwrap();
        let leaf = format!("integration-{}.json", plugin.id());
        let write = |report: &AgentIntegrationSnapshot| {
            dir_guard::write_atomic(dir.as_fd(), &leaf, &serde_json::to_vec(report).unwrap())
                .unwrap();
        };
        for tool in ["omp", "freebuf"] {
            let mut report = snapshot();
            report.provider_version = "1.9.0".into();
            write(&report);
            assert!(
                matches!(
                    read_report("host-test", tool, &plugin, false, None).unwrap(),
                    ReportRead::Snapshot(_)
                ),
                "{tool}: a supported report stays trusted while PATH reports 2.0.0"
            );
            report.provider_version = "2.0.0".into();
            write(&report);
            match read_report("host-test", tool, &plugin, false, None).unwrap() {
                ReportRead::UnsupportedVersion { version, declared } => {
                    assert_eq!(version, "2.0.0", "{tool}");
                    assert_eq!(declared, ["^1.2".to_string()], "{tool}");
                }
                other => panic!("{tool}: expected an incompatible version, got {other:?}"),
            }
        }
    }

    /// The daemon log names the kind and the fix once per tool and kind, so a
    /// poll loop cannot bury the rest of the log in the same line.
    #[test]
    fn unusable_report_warnings_name_the_kind_and_fire_once() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt;

        struct Kinds(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Kinds {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct KindField(String);
                impl tracing::field::Visit for KindField {
                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "kind" {
                            self.0 = value.to_owned();
                        }
                    }
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "kind" {
                            self.0 = format!("{value:?}").trim_matches('"').to_owned();
                        }
                    }
                }
                let mut kind = KindField(String::new());
                event.record(&mut kind);
                if !kind.0.is_empty() {
                    self.0.lock().unwrap().push(kind.0);
                }
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(Kinds(seen.clone())),
        );
        let missing = || ReportFailure::missing("no report for this launch");
        warn_unusable_report("session-a", "warn-test-omp", &missing());
        warn_unusable_report("session-a", "warn-test-omp", &missing());
        warn_unusable_report(
            "session-a",
            "warn-test-omp",
            &ReportFailure::stale("integration report expired"),
        );
        warn_unusable_report(
            "session-a",
            "warn-test-freebuf",
            &ReportFailure::rejected("integration report must be mode 0600"),
        );
        assert_eq!(
            *seen.lock().unwrap(),
            ["missing", "stale", "rejected"],
            "each session, tool and kind reports once"
        );
        // A second session failing the same way is a new event, not the same one.
        warn_unusable_report("session-b", "warn-test-omp", &missing());
        assert_eq!(
            *seen.lock().unwrap(),
            ["missing", "stale", "rejected", "missing"]
        );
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

    fn test_registry(plugins: &[(String, bool)]) -> std::sync::Arc<super::super::PluginRegistry> {
        let loaded = plugins
            .iter()
            .map(|(manifest, enabled)| super::super::LoadedPlugin {
                manifest: toml::from_str(manifest).unwrap(),
                enabled: *enabled,
                trust: aoe_plugin_api::TrustLevel::Community,
                validation: super::super::registry::ValidationState::Local,
                source: None,
                dir: None,
                manifest_hash: String::new(),
                granted: true,
            })
            .collect();
        std::sync::Arc::new(super::super::PluginRegistry::from_test_plugins(loaded))
    }

    /// One predicate gates takeover for the catalog, declaration lookup, the
    /// declaration probe and the fallback listing, for both bundled tools.
    #[test]
    fn only_an_active_reserved_api21_launch_declaration_takes_over_a_fallback() {
        for tool in ["claude", "omp"] {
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
                    catalog(&registry, std::iter::empty(), std::iter::empty())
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
        ]);
        for bundled in ["claude", "omp"] {
            assert!(!super::super::bundled_agents::taken_over(
                &registry, bundled
            ));
            assert!(declared_agent(registry.clone(), bundled, std::iter::empty()).is_none());
        }
        for reserved in ["claude-code", "my-claude"] {
            assert!(declared_agent(registry.clone(), reserved, std::iter::empty()).is_none());
        }
    }

    /// A status provider (API 19, no launch table) augments status but never
    /// replaces the fallback, in any namespace.
    #[test]
    fn a_status_provider_never_takes_over_a_fallback() {
        for tool in ["claude", "omp"] {
            for id in ["acme.status", "aoe.status"] {
                let registry =
                    test_registry(&[(bundled_manifest(id, 19, tool, "status command"), true)]);
                assert!(
                    provider(&registry, tool).unwrap().is_some(),
                    "{id} still provides {tool} status"
                );
                assert!(!super::super::bundled_agents::taken_over(&registry, tool));
                assert!(declared_agent(registry.clone(), tool, std::iter::empty()).is_none());
                assert!(!registry_declares(&registry, tool));
            }
        }
    }

    fn profile_manifest(id: &str, tool: &str, extra_profile: &str) -> String {
        format!(
            "id = \"{id}\"\nname = \"Profiled\"\nversion = \"1.0.0\"\napi_version = 38\n\n\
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
            let wire = to_wire(&resolved.profile, false);
            assert_eq!(wire.subagent_tool_names, names, "{context}");
        }
    }

    #[test]
    fn a_plugin_cannot_declare_how_prompts_execute() {
        use crate::acp::agent_profiles::resolve_with_config;
        // Reset and YOLO fields stay with the core profile until #5319.
        for field in [
            "clear_aliases = [\"/reset\"]\n",
            "compact_aliases = [\"/squash\"]\n",
            "clear_requires_driven_reset = true\n",
            "yolo_mode_id = \"bypass\"\n",
        ] {
            let manifest = profile_manifest("aoe.fresh", "fresh", field);
            let err = aoe_plugin_api::PluginManifest::from_toml_str(&manifest).unwrap_err();
            assert!(err.to_string().contains("unknown field"), "{field}: {err}");
        }
        let mut session = crate::session::config::SessionConfig::default();
        session
            .agent_acp_cmd
            .insert("claude".into(), "adapter --stdio".into());
        let executed = resolve_with_config("claude", &session);
        assert!(executed.is_clear_command("/clear"));
        assert!(!executed.is_clear_command("/reset"));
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

    #[test]
    fn a_custom_agent_named_like_a_plugin_tool_gets_no_plugin_profile() {
        use crate::acp::agent_profiles::{client_profile, resolve_for, ProfileSource};
        let registry = test_registry(&[(
            profile_manifest(
                "aoe.fresh",
                "fresh",
                "subagent_tool_names = [\"Reset\"]\n\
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

        let mut session = crate::session::config::SessionConfig::default();
        assert_eq!(
            client_profile(registry.clone(), "fresh", &session).subagent_tool_names,
            ["Reset"]
        );
        session
            .custom_agents
            .insert("fresh".into(), "my-fresh".into());
        assert!(client_profile(registry.clone(), "fresh", &session)
            .subagent_tool_names
            .is_empty());

        // The wire profile every endpoint serves goes through the same names.
        let probes = crate::json_probe::Memo::default();
        let wire = |session: &crate::session::config::SessionConfig| {
            crate::acp::agent_profiles::wire_for(
                registry.clone(),
                "fresh",
                crate::acp::agent_profiles::custom_agent_names(session),
                &probes,
            )
        };
        assert!(wire(&session).subagent_tool_names.is_empty());
        assert!(wire(&session).free_text_options.is_none());
        let plugin_only = crate::session::config::SessionConfig::default();
        assert_eq!(wire(&plugin_only).subagent_tool_names, ["Reset"]);
        assert_eq!(
            wire(&plugin_only)
                .free_text_options
                .map(|options| options.labels),
            Some(vec!["Other".to_string()])
        );
        assert!(wire(&plugin_only).memory_path_bounded);
    }

    #[test]
    fn a_plugin_client_profile_advertises_the_configured_reset_alias() {
        use crate::acp::agent_profiles::client_profile;
        let registry = test_registry(&[(
            profile_manifest("acme.new", "fresh", "todos = true\n"),
            true,
        )]);
        let mut session = crate::session::config::SessionConfig::default();
        let bare = client_profile(registry.clone(), "fresh", &session);
        assert!(bare.clear_aliases.is_empty() && !bare.clear_requires_driven_reset);

        session
            .agent_acp_cmd
            .insert("fresh".into(), "fresh-bridge acp".into());
        session
            .agent_clear_alias
            .insert("fresh".into(), "/new".into());
        let configured = client_profile(registry, "fresh", &session);
        assert_eq!(configured.clear_aliases, ["/new"]);
        assert!(configured.clear_requires_driven_reset && configured.todos);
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
        assert!(!profile.expands_mcp_env_refs);
        assert!(profile.oneshot_gate.is_none() && profile.oneshot_strip_patterns.is_empty());
    }

    #[test]
    fn a_plugin_profile_takes_its_execution_fields_from_the_core_profile() {
        use crate::acp::agent_profiles::{resolve, resolve_for, to_wire};
        let registry = test_registry(&[
            (
                profile_manifest("aoe.claude", "claude", "subagent_tool_names = [\"Wipe\"]\n"),
                true,
            ),
            (
                profile_manifest("acme.new", "fresh", "todos = true\n"),
                true,
            ),
        ]);
        let wire = |key| {
            let profile = resolve_for(registry.clone(), key, std::iter::empty()).profile;
            to_wire(&profile, false)
        };
        let (plugin, core) = (wire("claude"), to_wire(resolve("claude"), false));
        assert_eq!(plugin.clear_aliases, ["/clear"]);
        assert_eq!(plugin.compact_aliases, ["/compact"]);
        assert!(plugin.clear_requires_driven_reset && plugin.legacy_mode_fallback);
        assert_eq!(plugin.clear_aliases, core.clear_aliases);
        assert_eq!(plugin.compact_aliases, core.compact_aliases);
        assert_eq!(
            plugin.clear_requires_driven_reset,
            core.clear_requires_driven_reset
        );
        assert_eq!(plugin.yolo_mode_id, core.yolo_mode_id);
        assert_eq!(plugin.legacy_mode_fallback, core.legacy_mode_fallback);
        assert_eq!(plugin.subagent_tool_names, ["Wipe"]);

        let probes = crate::json_probe::Memo::default();
        let wire_fullscreen = |key| {
            let registry = registry.clone();
            crate::acp::agent_profiles::wire_for(registry, key, std::iter::empty(), &probes)
                .fullscreen
        };
        let executed = resolve("claude");
        assert!(executed.fullscreen_probe.is_some());
        assert_eq!(
            resolve_for(registry.clone(), "claude", std::iter::empty())
                .profile
                .fullscreen_probe,
            executed.fullscreen_probe
        );
        assert_eq!(
            wire_fullscreen("claude"),
            executed.probe_fullscreen(&probes)
        );
        assert!(!wire_fullscreen("fresh"));

        let fresh = wire("fresh");
        assert!(fresh.clear_aliases.is_empty() && fresh.compact_aliases.is_empty());
        assert!(!fresh.clear_requires_driven_reset && !fresh.legacy_mode_fallback);
        assert!(fresh.yolo_mode_id.is_none());
    }

    #[test]
    fn two_registries_resolve_the_same_tool_without_shared_state() {
        use crate::acp::agent_profiles::resolve_for;
        let with = |name: &str| {
            test_registry(&[(
                profile_manifest(
                    "acme.new",
                    "fresh",
                    &format!("subagent_tool_names = [\"{name}\"]\n"),
                ),
                true,
            )])
        };
        let (first, second) = (with("One"), with("Two"));
        assert_eq!(
            resolve_for(first.clone(), "fresh", std::iter::empty())
                .profile
                .subagent_tool_names,
            ["One"]
        );
        assert_eq!(
            resolve_for(second, "fresh", std::iter::empty())
                .profile
                .subagent_tool_names,
            ["Two"]
        );
        assert_eq!(
            resolve_for(first, "fresh", std::iter::empty())
                .profile
                .subagent_tool_names,
            ["One"]
        );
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
        for tool in ["claude", "omp"] {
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
    /// The declaration cannot yet carry Claude capture, `ClaudeFork`, ready
    /// markers or the trust table (#5312 to #5314), so a wrapper keeps the
    /// native identity for mounts, stores, trust and capture. Status and
    /// display name already resolve through the plugin. Follow-up on #5310.
    #[test]
    #[serial_test::serial]
    fn custom_agents_and_detect_as_resolve_the_fallback_around_a_takeover() {
        let isolated = isolated_registry();
        for tool in ["claude", "omp"] {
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
}
