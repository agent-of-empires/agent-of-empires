//! Plugin manifest types for the Agent of Empires plugin system.

pub mod acp;
pub mod agent_integration;
mod capability;
mod id;
pub mod integrity;
mod manifest;
mod mcp;
pub mod session;
pub mod suggestions;

pub use capability::{CapabilityId, TrustLevel, KNOWN_CAPABILITIES};
pub use id::{InvalidPluginId, PluginId};
pub use manifest::{
    deep_link_value_ok, lucide_icon_name_ok, page_entry_path_ok, screenshot_path_ok, BuildStep,
    ClientAction, CommandCliContext, CommandContribution, CommandGroupContribution, HooksSpec,
    KeybindContribution, ManifestError, McpRewriteHook, McpRewriteScope, ObjectFieldContribution,
    ObjectFieldType, OptionSource, PagePlacement, PluginManifest, ProviderCall, RuntimeSpec,
    Screenshot, SettingContribution, SettingType, StatusContribution, ThemeContribution,
    UiContribution, UiSlot, MAX_SCREENSHOTS, MCP_REWRITE_DEFAULT_TIMEOUT_MS,
    MCP_REWRITE_MAX_TIMEOUT_MS, PROVIDER_CALL_DEFAULT_MAX_BYTES, PROVIDER_CALL_DEFAULT_TIMEOUT_MS,
    PROVIDER_CALL_MAX_BYTES, PROVIDER_CALL_MAX_TIMEOUT_MS, PROVIDER_CALL_METHOD_PREFIX,
};
pub use suggestions::{
    CheckStatus, SetChecks, SetSuggestions, SetupCheck, Suggestion, SuggestionDraft, SuggestionFix,
    SuggestionGroup, SuggestionSource, SuggestionsError, SuggestionsSpec,
};

pub use mcp::{
    is_valid_mcp_server_name, mcp_prefix, MCP_CONFIRM_CAPABILITY, MCP_CONFIRM_METHOD,
    MCP_SERVE_CAPABILITY, MCP_SERVE_MAX_PER_PLUGIN,
};

/// Rises at most once per release: see "Plugin API version" in CONTRIBUTING.md.
pub const API_VERSION: u32 = 76;

/// The last release's `API_VERSION`. `release-plz.yml` rewrites this line in the release PR.
///
/// Until v1.31.0 it is a baseline, not a shipped number: v1.30.0 shipped 53, and the unreleased
/// keys since then are gated at up to 76.
#[cfg(test)]
const RELEASED_API_VERSION: u32 = 75;

#[cfg(test)]
mod tests {
    use super::{API_VERSION, RELEASED_API_VERSION};

    #[test]
    fn api_version_rises_at_most_once_per_release() {
        assert!(
            (RELEASED_API_VERSION..=RELEASED_API_VERSION + 1).contains(&API_VERSION),
            "API_VERSION is {API_VERSION}, but the last release's is {RELEASED_API_VERSION}: never go \
             below that or more than one above it. Keep main's number and gate new keys at it \
             (CONTRIBUTING.md, \"Plugin API version\")"
        );
    }
}
