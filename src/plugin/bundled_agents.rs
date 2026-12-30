//! Offline agent contracts, not installed plugins or implicit capability grants.
//!
//! Only an active, approved declaration can supersede these defaults. Launch
//! stays host-side so disabling a plugin leaves a launchable command; status
//! does not. Without a declaration, the OMP fallback reads no pane-derived
//! status, while the Claude, OpenCode and Antigravity fallbacks read pane status
//! through their native detectors.

use std::sync::LazyLock;

use crate::agents::{
    AgentDef, ForkStrategy, ResumeStrategy, SessionCaptureBackend, SessionCaptureContext,
    SessionCaptureSpec, SessionSupport,
};

use super::agent_definition::DefinitionData;

fn manifest(source: &str, tool: &str) -> aoe_plugin_api::PluginManifest {
    let manifest = aoe_plugin_api::PluginManifest::from_toml_str(source)
        .unwrap_or_else(|e| panic!("bundled {tool} fallback declaration must validate: {e}"));
    assert_eq!(manifest.agent_integrations.len(), 1);
    assert_eq!(manifest.agent_integrations[0].tool, tool);
    manifest
}

/// Claude's fork, which a manifest cannot declare yet.
pub(crate) const CLAUDE_FORK_ARGS: &str = "--resume {parent} --fork-session --session-id {child}";

// Required-value root options: https://code.claude.com/docs/en/cli-reference
const CLAUDE_SCAN_VALUE_OPTIONS: &[&str] = &[
    "--add-dir",
    "--advisor",
    "--agent",
    "--agents",
    "--allowedTools",
    "--allowed-tools",
    "--append-subagent-system-prompt",
    "--append-subagent-system-prompt-file",
    "--append-system-prompt",
    "--append-system-prompt-file",
    "--autocompact",
    "--betas",
    "--channels",
    "--correlation-id",
    "--dangerously-load-development-channels",
    "--debug-file",
    "--disallowedTools",
    "--disallowed-tools",
    "--effort",
    "--environment",
    "--exec",
    "--fallback-model",
    "--input-format",
    "--json-schema",
    "--max-budget-usd",
    "--max-turns",
    "--mcp-config",
    "--metadata",
    "--model",
    "--name",
    "-n",
    "--output-format",
    "--permission-mode",
    "--permission-prompt-tool",
    "--permission-prompts",
    "--plugin-dir",
    "--plugin-url",
    "--ref",
    "--session-id",
    "--setting-sources",
    "--settings",
    "--system-prompt",
    "--system-prompt-file",
    "--system-prompt-snapshot",
    "--teammate-mode",
    "--tools",
];

static CLAUDE_MANIFEST: LazyLock<aoe_plugin_api::PluginManifest> =
    LazyLock::new(|| manifest(include_str!("../../assets/agents/claude.toml"), "claude"));
static CLAUDE_DATA: LazyLock<DefinitionData<'static>> =
    LazyLock::new(|| DefinitionData::new(&CLAUDE_MANIFEST.agent_integrations[0]));
/// The declaration lacks the pane detector, non-strict hook installation, session support and
/// fork: a manifest cannot declare Claude capture, which `resume` and `fork` require.
static CLAUDE: LazyLock<AgentDef<'static>> = LazyLock::new(|| {
    let mut definition = CLAUDE_DATA
        .definition(&CLAUDE_MANIFEST.agent_integrations[0], false)
        .expect("bundled Claude fallback must declare a command");
    definition.detect_status = crate::tmux::status_detection::detect_claude_status;
    definition.pane_detection = crate::agents::PaneDetection::Manifest;
    definition.fork_strategy = ForkStrategy::Template(CLAUDE_FORK_ARGS);
    definition.structured_fork = true;
    definition.scan_value_options = CLAUDE_SCAN_VALUE_OPTIONS;
    if let Some(hooks) = definition.hook_config.as_mut() {
        hooks.strict = false;
    }
    definition.session_support = Some(SessionSupport {
        resume: ResumeStrategy::FlagPair {
            existing: "--resume",
            new_session: "--session-id",
        },
        capture: Some(SessionCaptureSpec {
            backend: SessionCaptureBackend::Claude,
            host: SessionCaptureContext::PaneScoped,
            sandbox: SessionCaptureContext::PaneScoped,
            preassign: false,
        }),
    });
    definition
});

static OMP_MANIFEST: LazyLock<aoe_plugin_api::PluginManifest> =
    LazyLock::new(|| manifest(include_str!("../../assets/agents/omp.toml"), "omp"));
static OMP_DATA: LazyLock<DefinitionData<'static>> =
    LazyLock::new(|| DefinitionData::new(&OMP_MANIFEST.agent_integrations[0]));
static OMP: LazyLock<AgentDef<'static>> = LazyLock::new(|| {
    let mut definition = OMP_DATA
        .definition(&OMP_MANIFEST.agent_integrations[0], false)
        .expect("bundled OMP fallback must declare a command");
    definition.display_name = "Oh My Pi";
    definition.pane_detection = crate::agents::PaneDetection::HookOnly;
    definition
});

static OPENCODE_MANIFEST: LazyLock<aoe_plugin_api::PluginManifest> = LazyLock::new(|| {
    manifest(
        include_str!("../../assets/agents/opencode.toml"),
        "opencode",
    )
});
static OPENCODE_DATA: LazyLock<DefinitionData<'static>> =
    LazyLock::new(|| DefinitionData::new(&OPENCODE_MANIFEST.agent_integrations[0]));
/// The declaration cannot express the pane detector, the store fork or OpenCode's
/// preassigned host capture yet.
static OPENCODE: LazyLock<AgentDef<'static>> = LazyLock::new(|| {
    let mut definition = OPENCODE_DATA
        .definition(&OPENCODE_MANIFEST.agent_integrations[0], false)
        .expect("bundled OpenCode fallback must declare a command");
    definition.detect_status = crate::tmux::status_detection::detect_opencode_status;
    definition.pane_detection = crate::agents::PaneDetection::Manifest;
    definition.set_default_command = true;
    definition.session_support = Some(SessionSupport {
        resume: ResumeStrategy::Flag("--session"),
        capture: Some(SessionCaptureSpec {
            backend: SessionCaptureBackend::OpenCode,
            host: SessionCaptureContext::Preassigned,
            sandbox: SessionCaptureContext::Unsupported,
            preassign: false,
        }),
    });
    definition.fork_strategy = ForkStrategy::EitherGeneration {
        legacy: &ForkStrategy::Flag("--fork"),
        current: &ForkStrategy::ServeFork,
    };
    definition.legacy_help_flag = Some("--fork");
    definition.spans_agent_generations = true;
    definition
});

static ANTIGRAVITY_MANIFEST: LazyLock<aoe_plugin_api::PluginManifest> = LazyLock::new(|| {
    manifest(
        include_str!("../../assets/agents/antigravity.toml"),
        "antigravity",
    )
});
static ANTIGRAVITY_DATA: LazyLock<DefinitionData<'static>> =
    LazyLock::new(|| DefinitionData::new(&ANTIGRAVITY_MANIFEST.agent_integrations[0]));
static ANTIGRAVITY: LazyLock<AgentDef<'static>> = LazyLock::new(|| {
    let mut definition = ANTIGRAVITY_DATA
        .definition(&ANTIGRAVITY_MANIFEST.agent_integrations[0], false)
        .expect("bundled Antigravity fallback must declare a command");
    definition.detect_status = crate::tmux::status_detection::detect_antigravity_status;
    definition.pane_detection = crate::agents::PaneDetection::Manifest;
    definition
});

fn manifests() -> [&'static aoe_plugin_api::PluginManifest; 4] {
    [
        &CLAUDE_MANIFEST,
        &OMP_MANIFEST,
        &OPENCODE_MANIFEST,
        &ANTIGRAVITY_MANIFEST,
    ]
}

/// First-wave takeovers do not remove the built-in or change non-Terminal routing.
pub(crate) fn host_terminal_provider(tool: &str) -> Option<&'static str> {
    match tool {
        "prime-agent" => Some("agent-of-empires.prime-agent"),
        _ => None,
    }
}

pub fn contains(tool: &str) -> bool {
    manifests()
        .into_iter()
        .flat_map(|manifest| &manifest.agent_integrations)
        .any(|entry| entry.tool == tool)
}

/// The sandbox mounts each fallback declares, with its tool. Registry-free, so
/// store layout never depends on which plugins are loaded.
pub(crate) fn sandbox_mounts() -> impl Iterator<
    Item = (
        &'static str,
        &'static aoe_plugin_api::agent_integration::AgentSandboxMount,
    ),
> {
    manifests()
        .into_iter()
        .flat_map(|manifest| &manifest.agent_integrations)
        .flat_map(|entry| {
            entry
                .sandbox_mounts
                .iter()
                .map(|mount| (entry.tool.as_str(), mount))
        })
}

/// Static fallback metadata; callers decide whether an approved declaration takes over.
pub(crate) fn definitions() -> impl Iterator<Item = &'static AgentDef<'static>> {
    [&*CLAUDE, &*OMP, &*OPENCODE, &*ANTIGRAVITY].into_iter()
}

/// The fallback identity for `tool`, even once an approved declaration has
/// taken over its listing. A session stored with the fallback's own command
/// keeps that native identity, and its pane detector stays available.
pub(crate) fn definition(tool: &str) -> Option<&'static AgentDef<'static>> {
    definitions().find(|agent| agent.name == tool)
}

/// Whether an approved declaration for the bundled `tool` supersedes its fallback.
pub(crate) fn taken_over(registry: &std::sync::Arc<super::PluginRegistry>, tool: &str) -> bool {
    contains(tool)
        && super::agent_integration::declared_agent(registry.clone(), tool, std::iter::empty())
            .is_some()
}

#[cfg(test)]
mod tests {
    use crate::agents::{DetectionMethod, YoloMode};

    /// With no plugin, `antigravity` launches and reads panes as the old built-in did.
    #[test]
    fn antigravity_fallback_keeps_the_built_in_launch_contract() {
        let agent = super::definition("antigravity").expect("bundled fallback");
        assert!(matches!(agent.detection, DetectionMethod::Which("agy")));
        assert!(matches!(
            agent.yolo,
            Some(YoloMode::CliFlag("--dangerously-skip-permissions"))
        ));
        assert!(std::ptr::fn_addr_eq(
            agent.detect_status,
            crate::tmux::status_detection::detect_antigravity_status
                as fn(&str) -> crate::session::Status
        ));
    }
}
