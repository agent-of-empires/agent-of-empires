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
    ClientAction, CommandContribution, CommandGroupContribution, HooksSpec, KeybindContribution,
    ManifestError, McpRewriteHook, McpRewriteScope, ObjectFieldContribution, ObjectFieldType,
    OptionSource, PagePlacement, PluginManifest, ProviderCall, RuntimeSpec, Screenshot,
    SettingContribution, SettingType, StatusContribution, ThemeContribution, UiContribution,
    UiSlot, MAX_SCREENSHOTS, MCP_REWRITE_DEFAULT_TIMEOUT_MS, MCP_REWRITE_MAX_TIMEOUT_MS,
    PROVIDER_CALL_DEFAULT_MAX_BYTES, PROVIDER_CALL_DEFAULT_TIMEOUT_MS, PROVIDER_CALL_MAX_BYTES,
    PROVIDER_CALL_MAX_TIMEOUT_MS, PROVIDER_CALL_METHOD_PREFIX,
};
pub use suggestions::{
    CheckStatus, SetChecks, SetSuggestions, SetWorkItems, SetupCheck, Suggestion, SuggestionDraft,
    SuggestionFix, SuggestionSource, SuggestionsError, SuggestionsSpec, WorkFacet, WorkItem,
    WorkLink, WorkSource, WorkSourceMetadata, WorkSourcesSpec, WorkState,
};

pub use mcp::{
    is_valid_mcp_server_name, mcp_prefix, MCP_CONFIRM_CAPABILITY, MCP_CONFIRM_METHOD,
    MCP_SERVE_CAPABILITY, MCP_SERVE_MAX_PER_PLUGIN,
};

pub const API_VERSION: u32 = 74;
