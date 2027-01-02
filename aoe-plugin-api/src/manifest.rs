use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CapabilityId, PluginId, API_VERSION, MCP_CONFIRM_CAPABILITY, MCP_SERVE_CAPABILITY};

/// Parsed and validated `aoe-plugin.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PluginManifest {
    pub id: PluginId,
    /// Human-readable display name.
    pub name: String,
    pub version: String,
    /// Manifest schema / host API version this manifest targets.
    pub api_version: u32,
    #[serde(default)]
    pub description: String,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screenshots: Vec<Screenshot>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_asset: Option<String>,

    /// Runtime resource/effect capabilities, not static contributions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityId>,

    /// Commands the plugin contributes to the palette and CLI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandContribution>,

    /// Named groups that nest their commands under one CLI verb (API v27).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_groups: Vec<CommandGroupContribution>,

    /// Keybinds the plugin contributes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keybinds: Vec<KeybindContribution>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<SettingContribution>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setting_defaults: BTreeMap<String, toml::Value>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<ThemeContribution>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status: Vec<StatusContribution>,

    /// Provider-native status and terminal prompt replies. Requires API v19
    /// and the `session.integration` capability.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_integrations: Vec<crate::agent_integration::AgentIntegrationContribution>,

    /// Host-rendered UI slots the plugin may populate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui: Vec<UiContribution>,

    /// The worker entrypoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSpec>,

    /// Read-only work suggestions and the criteria they come in; grants no
    /// session execution authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<crate::suggestions::SuggestionsSpec>,

    /// Host hooks the worker serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<HooksSpec>,

    /// Worker methods the host may call on the plugin's behalf (`api_version >= 30`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_calls: Vec<ProviderCall>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aoe_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandContribution {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ClientAction>,
    /// Group id this command nests under as `aoe <group> <id>` (API v27).
    /// Ungrouped commands keep their flat top-level name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<CommandCliContext>,
}

const COMMAND_CLI_API_VERSION: u32 = 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCliContext {
    Daemon,
    Session,
}

/// A CLI verb that nests the commands naming it as `aoe <id> <command-id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandGroupContribution {
    pub id: String,
    #[serde(default)]
    pub about: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ClientAction {
    OpenUiLink { slot: UiSlot, id: String },
}

/// A keybind the plugin contributes, binding a key chord to a command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeybindContribution {
    /// Command id this binds to (a plugin command or a core command).
    pub command: String,
    /// Key chord, e.g. `Ctrl+K`.
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingContribution {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// Value type. Drives the rendered widget and server-side validation.
    #[serde(rename = "type", default)]
    pub value_type: SettingType,
    /// Allowed values for a `select`; ignored otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Inclusive bounds for an `integer`; ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<toml::Value>,
    /// Group under an "Advanced" fold on the settings surfaces.
    #[serde(default)]
    pub advanced: bool,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_source: Option<OptionSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<ObjectFieldContribution>,
    /// The item field that holds each `object_list` row's stable id (API v9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id_key: Option<String>,
    /// Inclusive item-count bounds for an `object_list` (API v9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Also settable per registered project, falling back to the global value (API v18).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub per_project: bool,
}

/// A host option source a `dynamic_select` draws its choices from (API v9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OptionSource {
    #[serde(rename = "acp.agents")]
    AcpAgents,
    #[serde(rename = "acp.models")]
    AcpModels,
    #[serde(rename = "acp.modes")]
    AcpModes,
    #[serde(rename = "projects")]
    Projects,
    #[serde(rename = "groups")]
    Groups,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectFieldContribution {
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "type", default)]
    pub value_type: ObjectFieldType,
    /// Whether the item must carry a non-empty value for this field.
    #[serde(default)]
    pub required: bool,
    /// Render a `string` field as a multi-line textarea. Ignored otherwise. v11.
    #[serde(default)]
    pub multiline: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<toml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_source: Option<OptionSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectFieldType {
    #[default]
    String,
    #[serde(alias = "boolean")]
    Bool,
    Integer,
    Select,
    DynamicSelect,
    DynamicMultiSelect,
    Cron,
    /// A freeform list of user-typed strings (API v14).
    StringList,
}

fn validate_object_list_settings(
    i: usize,
    s: &SettingContribution,
    setting_keys: &std::collections::HashSet<&str>,
    agent_setting_keys: &std::collections::HashSet<&str>,
    check: &mut impl FnMut(bool, String),
) {
    match s.value_type {
        SettingType::DynamicSelect => {
            check(
                s.option_source.is_some(),
                format!("settings[{i}] is a dynamic_select but declares no option_source"),
            );
            check(
                s.fields.is_empty(),
                format!("settings[{i}] is a dynamic_select and must not declare object fields"),
            );
            let mut dep_seen = std::collections::HashSet::new();
            for dep in &s.depends_on {
                check(
                    dep != &s.key,
                    format!("settings[{i}]: depends_on must not reference itself"),
                );
                check(
                    setting_keys.contains(dep.as_str()),
                    format!("settings[{i}]: depends_on {dep:?} is not a sibling setting"),
                );
                check(
                    dep_seen.insert(dep.as_str()),
                    format!("settings[{i}]: depends_on {dep:?} is listed twice"),
                );
            }
            if matches!(
                s.option_source,
                Some(OptionSource::AcpModels) | Some(OptionSource::AcpModes)
            ) {
                check(
                    s.depends_on
                        .iter()
                        .any(|d| agent_setting_keys.contains(d.as_str())),
                    format!(
                        "settings[{i}]: acp.models/acp.modes require a depends_on referencing an acp.agents setting"
                    ),
                );
            }
        }
        SettingType::ObjectList => {
            check(
                !s.fields.is_empty(),
                format!("settings[{i}] is an object_list but declares no fields"),
            );
            check(
                s.option_source.is_none() && s.depends_on.is_empty(),
                format!("settings[{i}] is an object_list; option_source/depends_on belong on its fields, not the list"),
            );
            check(
                match (s.min_items, s.max_items) {
                    (Some(lo), Some(hi)) => lo <= hi,
                    _ => true,
                },
                format!("settings[{i}].min_items must not exceed max_items"),
            );
            let id_key = s.item_id_key.as_deref().unwrap_or("_id");
            check(
                !id_key.trim().is_empty(),
                format!("settings[{i}].item_id_key must not be empty"),
            );
            let field_keys: std::collections::HashSet<&str> =
                s.fields.iter().map(|f| f.key.as_str()).collect();
            let agent_field_keys: std::collections::HashSet<&str> = s
                .fields
                .iter()
                .filter(|f| f.option_source == Some(OptionSource::AcpAgents))
                .map(|f| f.key.as_str())
                .collect();
            let mut seen = std::collections::HashSet::new();
            for (j, f) in s.fields.iter().enumerate() {
                check(
                    !f.key.is_empty(),
                    format!("settings[{i}].fields[{j}].key must not be empty"),
                );
                check(
                    seen.insert(f.key.as_str()),
                    format!("settings[{i}].fields[{j}].key {:?} is duplicated", f.key),
                );
                check(
                    f.key != id_key,
                    format!(
                        "settings[{i}].fields[{j}].key {:?} collides with the item id key",
                        f.key
                    ),
                );
                check(
                    f.value_type != ObjectFieldType::Select || !f.options.is_empty(),
                    format!("settings[{i}].fields[{j}] is a select but declares no options"),
                );
                let is_dynamic = matches!(
                    f.value_type,
                    ObjectFieldType::DynamicSelect | ObjectFieldType::DynamicMultiSelect
                );
                check(
                    is_dynamic == f.option_source.is_some(),
                    format!(
                        "settings[{i}].fields[{j}]: option_source is required for and exclusive to dynamic_select / dynamic_multi_select"
                    ),
                );
                check(
                    is_dynamic || f.depends_on.is_empty(),
                    format!(
                        "settings[{i}].fields[{j}]: depends_on is only valid on a dynamic_select / dynamic_multi_select"
                    ),
                );
                let mut dep_seen = std::collections::HashSet::new();
                for dep in &f.depends_on {
                    check(
                        dep != &f.key,
                        format!("settings[{i}].fields[{j}]: depends_on must not reference itself"),
                    );
                    check(
                        field_keys.contains(dep.as_str()),
                        format!(
                            "settings[{i}].fields[{j}]: depends_on {dep:?} is not a sibling field"
                        ),
                    );
                    check(
                        dep_seen.insert(dep.as_str()),
                        format!("settings[{i}].fields[{j}]: depends_on {dep:?} is listed twice"),
                    );
                }
                if matches!(
                    f.option_source,
                    Some(OptionSource::AcpModels) | Some(OptionSource::AcpModes)
                ) {
                    check(
                        f.depends_on
                            .iter()
                            .any(|d| agent_field_keys.contains(d.as_str())),
                        format!(
                            "settings[{i}].fields[{j}]: acp.models/acp.modes require a depends_on referencing an acp.agents field"
                        ),
                    );
                }
            }
        }
        _ => {
            check(
                s.option_source.is_none(),
                format!("settings[{i}]: option_source is only valid on a dynamic_select"),
            );
            check(
                s.depends_on.is_empty(),
                format!("settings[{i}]: depends_on is only valid on a dynamic_select"),
            );
            check(
                s.fields.is_empty(),
                format!("settings[{i}]: fields are only valid on an object_list"),
            );
        }
    }
}

fn validate_object_list_default(
    i: usize,
    s: &SettingContribution,
    items: &[toml::Value],
    check: &mut impl FnMut(bool, String),
) {
    let id_key = s.item_id_key.as_deref().unwrap_or("_id");
    for (k, item) in items.iter().enumerate() {
        let Some(table) = item.as_table() else {
            check(false, format!("settings[{i}].default[{k}] must be a table"));
            continue;
        };
        match table.get(id_key).and_then(|v| v.as_str()) {
            Some(v) if !v.trim().is_empty() => {}
            _ => check(
                false,
                format!("settings[{i}].default[{k}] must carry a non-empty {id_key:?} id"),
            ),
        }
        for key in table.keys() {
            check(
                key == id_key || s.fields.iter().any(|f| &f.key == key),
                format!("settings[{i}].default[{k}] has undeclared key {key:?}"),
            );
        }
        for f in &s.fields {
            match table.get(&f.key) {
                None => check(
                    !f.required,
                    format!(
                        "settings[{i}].default[{k}] is missing required field {:?}",
                        f.key
                    ),
                ),
                Some(v) => {
                    let type_ok = match f.value_type {
                        ObjectFieldType::String
                        | ObjectFieldType::Select
                        | ObjectFieldType::DynamicSelect
                        | ObjectFieldType::Cron => v.is_str(),
                        ObjectFieldType::Bool => v.as_bool().is_some(),
                        ObjectFieldType::Integer => v.as_integer().is_some(),
                        ObjectFieldType::DynamicMultiSelect | ObjectFieldType::StringList => {
                            v.as_array().is_some_and(|a| a.iter().all(|e| e.is_str()))
                        }
                    };
                    check(
                        type_ok,
                        format!(
                            "settings[{i}].default[{k}].{} does not match type {:?}",
                            f.key, f.value_type
                        ),
                    );
                    let empty_required = match f.value_type {
                        ObjectFieldType::DynamicMultiSelect | ObjectFieldType::StringList => {
                            v.as_array().is_none_or(|a| a.is_empty())
                        }
                        _ => v.as_str().map(|s| s.trim().is_empty()).unwrap_or(false),
                    };
                    if f.required && empty_required {
                        check(
                            false,
                            format!("settings[{i}].default[{k}].{} is required but empty", f.key),
                        );
                    }
                    if f.value_type == ObjectFieldType::Integer {
                        if let Some(iv) = v.as_integer() {
                            if let Some(lo) = f.min {
                                check(
                                    iv >= lo,
                                    format!(
                                        "settings[{i}].default[{k}].{} {iv} is below min {lo}",
                                        f.key
                                    ),
                                );
                            }
                            if let Some(hi) = f.max {
                                check(
                                    iv <= hi,
                                    format!(
                                        "settings[{i}].default[{k}].{} {iv} is above max {hi}",
                                        f.key
                                    ),
                                );
                            }
                        }
                    }
                    if f.value_type == ObjectFieldType::Select && !f.options.is_empty() {
                        if let Some(sv) = v.as_str() {
                            check(
                                f.options.iter().any(|o| o == sv),
                                format!(
                                    "settings[{i}].default[{k}].{} {sv:?} is not one of the options",
                                    f.key
                                ),
                            );
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingType {
    /// Free text, rendered as a text input.
    #[default]
    String,
    #[serde(alias = "boolean")]
    Bool,
    /// Integer, rendered as a number input (bounded by `min`/`max`).
    Integer,
    /// Closed set of strings, rendered as a select over `options`.
    Select,
    DynamicSelect,
    /// A repeatable list of structured items described by `fields` (API v9).
    ObjectList,
    /// A cron expression, rendered as a validated text field (API v9).
    Cron,
    /// A freeform list of user-typed strings (API v14).
    StringList,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeContribution {
    /// Name shown in the theme picker; must not collide with a builtin.
    pub name: String,
    /// Theme TOML path, relative to the plugin directory.
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusContribution {
    /// Stable identifier the host addresses this segment by.
    pub id: String,
    /// Human-readable text shown in the status surface.
    #[serde(default)]
    pub label: String,
}

pub const MAX_SCREENSHOTS: usize = 8;

/// The first schema with `terminal` on a page.
const PAGE_TERMINAL_API_VERSION: u32 = 61;
/// The first schema with `files` on a page.
const PAGE_FILES_API_VERSION: u32 = 63;
/// The first schema with `web_images` on a page.
const PAGE_WEB_IMAGES_API_VERSION: u32 = 64;
/// The first schema with `search` on a page.
const PAGE_SEARCH_API_VERSION: u32 = 75;
/// The first schema with the full pane matcher language, `input_box` and `markers`.
const PANE_MATCHER_API_VERSION: u32 = 76;

const SCREENSHOT_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screenshot {
    pub path: String,
    pub alt: String,
    /// Optional human-visible caption shown beneath the image.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caption: String,
}

pub fn screenshot_path_ok(path: &str) -> bool {
    relative_path_ok(path, &SCREENSHOT_EXTENSIONS)
}

/// A page `entry`: a plugin-relative `.html` path, same shape rules as screenshots.
pub fn page_entry_path_ok(path: &str) -> bool {
    relative_path_ok(path, &["html"])
}

fn relative_path_ok(path: &str, extensions: &[&str]) -> bool {
    in_tree_path_ok(path)
        && path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| extensions.contains(&ext.to_ascii_lowercase().as_str()))
}

fn in_tree_path_ok(path: &str) -> bool {
    if path.is_empty() || path.len() > 512 {
        return false;
    }
    if path.starts_with('/') || path.contains(':') || path.contains('\\') {
        return false;
    }
    if path.chars().any(char::is_control) {
        return false;
    }
    !path.split('/').any(|seg| seg == ".." || seg.is_empty())
}

pub fn lucide_icon_name_ok(name: &str) -> bool {
    if name.is_empty() || name.len() > 80 {
        return false;
    }
    name.split('-').all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiSlot {
    /// A segment in the dashboard status/top bar (global).
    StatusBar,
    /// A chip beside the logo in the dashboard top bar (global, API v17).
    HeaderStart,
    /// A badge on a session row (per session).
    RowBadge,
    RowColumn,
    /// A named sort option over a `RowColumn`'s scalar value (global).
    SortKey,
    /// A named filter over a `RowColumn`'s scalar value (global).
    FilterFacet,
    /// A card on the dashboard overview (global).
    Card,
    Pane,
    /// An action button next to a session's ACP composer controls (per session).
    ComposerAction,
    /// A badge in a session's detail view (per session).
    DetailBadge,
    /// A read-only status chip beside a session's composer (per session, API v25).
    ComposerStatus,
    HomePane,
    Notification,
    /// A full dashboard view rendered from a plugin HTML bundle (global, API v16).
    Page,
}

impl UiSlot {
    pub fn is_per_session(self) -> bool {
        matches!(
            self,
            UiSlot::RowBadge
                | UiSlot::RowColumn
                | UiSlot::Pane
                | UiSlot::ComposerAction
                | UiSlot::DetailBadge
                | UiSlot::ComposerStatus
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            UiSlot::StatusBar => "status-bar",
            UiSlot::HeaderStart => "header-start",
            UiSlot::RowBadge => "row-badge",
            UiSlot::RowColumn => "row-column",
            UiSlot::SortKey => "sort-key",
            UiSlot::FilterFacet => "filter-facet",
            UiSlot::Card => "card",
            UiSlot::Pane => "pane",
            UiSlot::ComposerAction => "composer-action",
            UiSlot::DetailBadge => "detail-badge",
            UiSlot::ComposerStatus => "composer-status",
            UiSlot::HomePane => "home-pane",
            UiSlot::Notification => "notification",
            UiSlot::Page => "page",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiContribution {
    pub slot: UiSlot,
    #[serde(default)]
    pub id: String,
    /// `page` only, like `icon` and `entry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Plugin-relative path to the page's HTML file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    /// `page` only: the plugin-relative folder whose scripts, styles, images and fonts the page may load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<String>,
    /// `page` only: the page may load `https:` images while its plugin is featured.
    #[serde(default, skip_serializing_if = "is_false")]
    pub web_images: bool,
    /// `page` only: the dashboard hands the page the `?link=` value of its URL.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deep_link: bool,
    /// `page` only: the provider call that answers what the user types in the command palette. Its results open the
    /// page with their deep-link value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// `page` only: where the dashboard lists the page, and how the open page is framed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PagePlacement>,
    /// `page` only: the page can show the session it opens in a split pane.
    #[serde(default, skip_serializing_if = "is_false")]
    pub split_view: bool,
    /// `page` only: the plugin's own `bool` setting that, while off, keeps the page out of the dashboard's lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<String>,
    /// `page` only: the program, relative to the plugin, and arguments of the page's terminal view. Always runs on the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal: Vec<String>,
    /// `pane` only: the worker pushes a stub and renders the content on `ui.pane.render`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub lazy: bool,
}

/// Where the dashboard lists a page, and how the open page is framed. A phone lists every page in its drawer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PagePlacement {
    /// A header button on a wide screen. The open page takes the full width, with Back.
    #[default]
    Header,
    /// A sidebar row (API v41). The open page keeps the session layout and has no Back button.
    Sidebar,
}

impl PagePlacement {
    pub fn as_str(self) -> &'static str {
        match self {
            PagePlacement::Header => "header",
            PagePlacement::Sidebar => "sidebar",
        }
    }
}

/// An opaque page deep-link value: 1 to 128 URL-safe characters, so it never needs escaping.
pub fn deep_link_value_ok(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

pub const PROVIDER_CALL_DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const PROVIDER_CALL_MAX_TIMEOUT_MS: u64 = 60_000;
pub const PROVIDER_CALL_DEFAULT_MAX_BYTES: usize = 1024 * 1024;
pub const PROVIDER_CALL_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Prefix of the JSON-RPC method the host sends the worker for a provider call.
pub const PROVIDER_CALL_METHOD_PREFIX: &str = "provider.";

/// A worker method callable through the daemon as `provider.<name>` (`api_version >= 30`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCall {
    /// `[a-z0-9_.-]+`, unique within the manifest.
    pub name: String,
    #[serde(default = "default_provider_call_timeout_ms")]
    pub timeout_ms: u64,
    /// Bounds both the serialized request params and the serialized reply result.
    #[serde(default = "default_provider_call_max_bytes")]
    pub max_bytes: usize,
}

fn default_provider_call_timeout_ms() -> u64 {
    PROVIDER_CALL_DEFAULT_TIMEOUT_MS
}

fn default_provider_call_max_bytes() -> usize {
    PROVIDER_CALL_DEFAULT_MAX_BYTES
}

pub const MCP_REWRITE_DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const MCP_REWRITE_MAX_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HooksSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_rewrite: Option<McpRewriteHook>,
}

/// Rewrites the MCP servers AoE forwards to a session's agent (`api_version >= 24`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpRewriteHook {
    #[serde(default)]
    pub applies_to: McpRewriteScope,
    #[serde(default = "default_mcp_rewrite_timeout_ms")]
    pub timeout_ms: u64,
    /// Lower runs first; ties break by plugin id.
    #[serde(default)]
    pub order: i32,
}

fn default_mcp_rewrite_timeout_ms() -> u64 {
    MCP_REWRITE_DEFAULT_TIMEOUT_MS
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpRewriteScope {
    #[default]
    Sandbox,
    All,
}

/// How the plugin's worker is launched.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RuntimeSpec {
    Command {
        /// argv; the first element is the program, the rest its arguments.
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        system: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        build: Vec<BuildStep>,
    },
    /// A worker binary downloaded from the source repo's GitHub release assets.
    ReleaseBinary {
        asset: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bin: Option<String>,
    },
}

/// One install/update build command for a `command` runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildStep {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
}

const KNOWN_PLATFORMS: [&str; 3] = ["linux", "macos", "windows"];

/// `skip_serializing_if` predicate for a defaulted `bool` flag.
fn is_false(b: &bool) -> bool {
    !*b
}

fn looks_like_path(arg: &str) -> bool {
    arg.contains('/') || arg.contains('\\') || std::path::Path::new(arg).is_absolute()
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ManifestError {
    #[error("manifest is not valid TOML: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("manifest targets api_version {found} but this host supports 1..={max}; upgrade aoe")]
    UnsupportedApiVersion { found: u64, max: u32 },
    #[error("manifest is invalid:\n{}", .0.join("\n"))]
    Invalid(Vec<String>),
}

fn declaration_character_ok(c: char) -> bool {
    !c.is_control()
        && unicode_general_category::get_general_category(c)
            != unicode_general_category::GeneralCategory::Format
}

fn declaration_word_ok(value: &str) -> bool {
    !value.is_empty()
        && !value.chars().any(|c| {
            c.is_whitespace()
                || !declaration_character_ok(c)
                || matches!(
                    c,
                    '{' | '}'
                        | ';'
                        | '|'
                        | '&'
                        | '$'
                        | '`'
                        | '\\'
                        | '"'
                        | '\''
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '#'
                        | '!'
                        | '~'
                )
        })
}

/// A command template with exactly one `{id}`; spaces are allowed, other
/// whitespace, braces and shell metacharacters are not.
fn resume_command_ok(value: &str) -> bool {
    value.len() <= 128
        && value == value.trim()
        && value.matches("{id}").count() == 1
        && value
            .replacen("{id}", "", 1)
            .split(' ')
            .all(|word| word.is_empty() || declaration_word_ok(word))
}

/// A bare `managed_argv` word: `[A-Za-z0-9][-A-Za-z0-9_]*`, at most 64 bytes.
fn managed_word_ok(value: &str) -> bool {
    value.len() <= crate::agent_integration::MANAGED_ARGV_TOKEN_MAX
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// A `managed_argv` option: `-` or `--` before a bare word, with no `=`.
fn managed_option_ok(value: &str) -> bool {
    value.len() <= crate::agent_integration::MANAGED_ARGV_TOKEN_MAX
        && value
            .strip_prefix("--")
            .or_else(|| value.strip_prefix('-'))
            .is_some_and(managed_word_ok)
}

/// Fork arguments: single-spaced options, with one `{parent}` and at most one
/// `{child}`, each right after an option.
fn fork_args_ok(value: &str) -> bool {
    let words: Vec<&str> = value.split(' ').collect();
    let count = |placeholder| words.iter().filter(|word| **word == placeholder).count();
    value.len() <= crate::agent_integration::AGENT_FORK_ARGS_MAX
        && count("{parent}") == 1
        && count("{child}") <= 1
        && words.iter().enumerate().all(|(index, word)| {
            if matches!(*word, "{parent}" | "{child}") {
                index > 0 && managed_option_ok(words[index - 1])
            } else {
                managed_option_ok(word)
            }
        })
}

/// At most [`MANAGED_ARGV_LIST_MAX`](crate::agent_integration::MANAGED_ARGV_LIST_MAX)
/// distinct entries, each accepted by `ok`.
fn managed_list_ok<'a>(
    list: impl ExactSizeIterator<Item = &'a String> + Clone,
    ok: fn(&str) -> bool,
) -> bool {
    list.len() <= crate::agent_integration::MANAGED_ARGV_LIST_MAX
        && list
            .clone()
            .enumerate()
            .all(|(index, value)| ok(value) && !list.clone().take(index).any(|seen| seen == value))
}

fn declaration_flag_ok(value: &str) -> bool {
    value.len() <= 128 && value.starts_with('-') && declaration_word_ok(value)
}

fn declaration_env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(name, "HOME" | "PATH" | "SHELL" | "USER" | "LOGNAME" | "PWD")
        && !["AOE_", "LD_", "DYLD_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn declaration_value_ok(value: &str) -> bool {
    value.len() <= DECLARATION_VALUE_MAX && value.chars().all(declaration_character_ok)
}

/// A worker RPC method name: dotted identifier segments, nothing else.
fn declaration_method_ok(method: &str) -> bool {
    (1..=64).contains(&method.len())
        && method.split('.').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with(|c: char| c.is_ascii_digit())
                && segment
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
}

/// A CLI verb or leaf name: one bare lowercase segment clap can carry.
fn cli_verb_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

/// A relative path of plain components, so it cannot leave the config directory.
fn declaration_rel_path_ok(path: &str) -> bool {
    use std::path::{Component, Path};
    (1..=crate::agent_integration::AGENT_HOOK_PATH_MAX).contains(&path.len())
        && path
            .chars()
            .all(|c| !c.is_control() && !matches!(c, ':' | ',' | '\\'))
        && path.split('/').all(|part| !part.is_empty() && part != ".")
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// A config-directory variable: a launch environment name that is not
/// credential-shaped, since the host reads its value as a directory.
fn declaration_config_dir_var_ok(name: &str) -> bool {
    name.len() <= 64
        && declaration_env_name_ok(name)
        && !name.starts_with("XDG_")
        && !["TOKEN", "SECRET", "KEY", "PASSWORD", "CREDENTIAL", "AUTH"]
            .iter()
            .any(|word| name.contains(word))
}

/// Checks a declared `config_dir_env_var`: well-formed, and declared with a safe
/// directory in `launch.container_env`, which is where the sandbox mounts it.
fn validate_config_dir_var(
    i: usize,
    table: &str,
    var: &str,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    check(
        declaration_config_dir_var_ok(var),
        format!(
            "agent_integrations[{i}].{table}.config_dir_env_var must be a non-credential \
             environment variable name"
        ),
    );
    check(
        integration
            .launch
            .as_ref()
            .and_then(|launch| launch.container_env.get(var))
            .is_some_and(|dir| crate::agent_integration::container_dir_ok(dir)),
        format!(
            "agent_integrations[{i}].{table}.config_dir_env_var must also be a \
             launch.container_env key whose value is a normalized absolute directory"
        ),
    );
    check(
        !integration
            .launch
            .as_ref()
            .is_some_and(|launch| launch.env.contains_key(var)),
        format!(
            "agent_integrations[{i}].{table}.config_dir_env_var must not also be a launch.env \
             key; launch.env would move the directory the host writes hooks, trust and \
             extension files under"
        ),
    );
}

/// A reset or compact alias: `/` then ASCII letters, digits, `-` or `_`, one token.
fn alias_ok(alias: &str) -> bool {
    alias.len() <= crate::agent_integration::AGENT_PROFILE_ALIAS_MAX
        && alias.strip_prefix('/').is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

fn profile_list_ok(values: &[String], text_ok: impl Fn(&str) -> bool) -> bool {
    values.len() <= crate::agent_integration::AGENT_PROFILE_LIST_MAX
        && values.iter().all(|value| {
            !value.is_empty()
                && value.len() <= crate::agent_integration::AGENT_PROFILE_STRING_MAX
                && value.chars().all(declaration_character_ok)
                && text_ok(value)
        })
        && values
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            == values.len()
}

/// End index of a `{n}`, `{n,}` or `{n,m}` repeat starting at `chars[i] == '{'`.
fn brace_quantifier(chars: &[char], i: usize) -> Option<usize> {
    let close = chars[i..].iter().position(|&c| c == '}')? + i;
    let body: String = chars[i + 1..close].iter().collect();
    let (lo, hi) = body.split_once(',').unwrap_or((&body, &body));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    (!lo.is_empty() && digits(lo) && digits(hi)).then_some(close)
}

/// True when any repeat (`*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`) applies to a group that holds
/// a quantifier or an alternation: such patterns backtrack catastrophically in the browser's
/// regex engine.
fn has_nested_quantifier(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut groups: Vec<bool> = Vec::new();
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            _ if in_class => in_class = chars[i] != ']',
            '[' => in_class = true,
            '(' => {
                groups.push(false);
                if chars.get(i + 1) == Some(&'?') {
                    i += 1;
                }
            }
            ')' => {
                let inner = groups.pop().unwrap_or(false);
                let repeated = match chars.get(i + 1) {
                    Some('*' | '+' | '?') => true,
                    Some('{') => brace_quantifier(&chars, i + 1).is_some(),
                    _ => false,
                };
                if inner && repeated {
                    return true;
                }
                if let Some(parent) = groups.last_mut() {
                    *parent |= inner;
                }
            }
            '*' | '+' | '?' | '|' => {
                if let Some(group) = groups.last_mut() {
                    *group = true;
                }
            }
            '{' => {
                if let Some(end) = brace_quantifier(&chars, i) {
                    if let Some(group) = groups.last_mut() {
                        *group = true;
                    }
                    i = end;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Number of quantifiers (`*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`) in the pattern, and whether
/// any atom carries a second one (`a+*`, `a{2}+`). A `?` that makes a quantifier lazy, and the
/// `?` of `(?:`, do not count. Sequential overlapping quantifiers backtrack polynomially in
/// the browser's regex engine, and a browser rejects a stacked quantifier.
fn quantifier_stats(pattern: &str) -> (usize, bool) {
    let chars: Vec<char> = pattern.chars().collect();
    let mut count = 0;
    let mut stacked = false;
    let mut in_class = false;
    let mut after_quantifier = false;
    let mut after_lazy = false;
    let mut i = 0;
    while i < chars.len() {
        let mut quantifier = false;
        let mut lazy = false;
        match chars[i] {
            '\\' => i += 1,
            _ if in_class => in_class = chars[i] != ']',
            '[' => in_class = true,
            '(' => i += usize::from(chars.get(i + 1) == Some(&'?')),
            '?' if after_quantifier => lazy = true,
            '*' | '+' | '?' => {
                count += 1;
                stacked |= after_lazy;
                quantifier = true;
            }
            '{' => {
                if let Some(end) = brace_quantifier(&chars, i) {
                    count += 1;
                    stacked |= after_lazy;
                    quantifier = true;
                    i = end;
                }
            }
            _ => {}
        }
        if quantifier && after_quantifier {
            stacked = true;
        }
        after_quantifier = quantifier;
        after_lazy = lazy;
        i += 1;
    }
    (count, stacked)
}

/// True when the pattern uses syntax the Rust `regex` crate accepts but a browser's
/// `RegExp` rejects or reads differently: every `(?` group but `(?:`, and the escapes `\A`,
/// `\z`, `\Z`, `\p`, `\P`, `\U`, `\a`, `\<`, `\>`, `\x{`, `\u{` and `\b{`, the Unicode-aware
/// `\d`, `\D`, `\s`, `\S`, `\w`, `\W`, `\b` and `\B` (browsers match ASCII only or a
/// narrower set), and inside a bracket class a nested `[` (POSIX classes), the set operators
/// `&&`, `--` and `~~`, or a leading `]` (a literal in Rust, an empty class in a browser).
fn has_rust_only_regex_syntax(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                let next = chars.get(i + 1);
                let braced = chars.get(i + 2) == Some(&'{');
                if matches!(
                    next,
                    Some(
                        'A' | 'z'
                            | 'Z'
                            | 'p'
                            | 'P'
                            | 'U'
                            | 'a'
                            | '<'
                            | '>'
                            | 'd'
                            | 'D'
                            | 's'
                            | 'S'
                            | 'w'
                            | 'W'
                            | 'b'
                            | 'B'
                    )
                ) || (matches!(next, Some('x' | 'u' | 'b')) && braced)
                {
                    return true;
                }
                i += 1;
            }
            _ if in_class => {
                let c = chars[i];
                if c == '[' || (matches!(c, '&' | '-' | '~') && chars.get(i + 1) == Some(&c)) {
                    return true;
                }
                in_class = c != ']';
            }
            '[' => {
                in_class = true;
                let first = i + 1 + usize::from(chars.get(i + 1) == Some(&'^'));
                if chars.get(first) == Some(&']') {
                    return true;
                }
            }
            '(' if chars.get(i + 1) == Some(&'?') && chars.get(i + 2) != Some(&':') => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn validate_tool_presentations(
    i: usize,
    presentations: &std::collections::BTreeMap<
        String,
        crate::agent_integration::AgentToolPresentationDeclaration,
    >,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        parse_tool_template, ToolTemplateFormat, ToolTemplatePart, TOOL_PRESENTATION_CHIPS_MAX,
        TOOL_PRESENTATION_CHIP_MAX, TOOL_PRESENTATION_CHIP_TEMPLATES_MAX,
        TOOL_PRESENTATION_CHIP_TEMPLATE_MAX, TOOL_PRESENTATION_FALLBACK_PRIMARY_MAX,
        TOOL_PRESENTATION_ICON_MAX, TOOL_PRESENTATION_LABEL_MAX, TOOL_PRESENTATION_OMIT_ARGS_MAX,
        TOOL_PRESENTATION_OMIT_ARG_MAX, TOOL_PRESENTATION_PRIMARY_ARGS_MAX,
        TOOL_PRESENTATION_PRIMARY_ARG_MAX, TOOL_PRESENTATION_PRIMARY_TEMPLATES_MAX,
        TOOL_PRESENTATION_PRIMARY_TEMPLATE_MAX, TOOL_PRESENTATION_TITLES_MAX,
        TOOL_PRESENTATION_TITLE_MAX,
    };
    let titles: Vec<String> = presentations.keys().cloned().collect();
    check(
        titles.len() <= TOOL_PRESENTATION_TITLES_MAX
            && titles.iter().all(|t| {
                !t.is_empty()
                    && t.len() <= TOOL_PRESENTATION_TITLE_MAX
                    && t.chars().all(declaration_character_ok)
            }),
        format!(
            "agent_integrations[{i}].profile.tool_presentations must name at most \
             {TOOL_PRESENTATION_TITLES_MAX} tools, each a nonempty printable title of at most \
             {TOOL_PRESENTATION_TITLE_MAX} bytes"
        ),
    );
    let text_ok = |value: &str, max: usize| {
        !value.is_empty()
            && value.chars().count() <= max
            && value.chars().all(declaration_character_ok)
    };
    // Unescaped in JSON, so the byte bounds hold in the `--execution` argv.
    let unescaped = |value: &str, max: usize| value.len() <= max && !value.contains(['"', '\\']);
    // At least one placeholder, so a template never shadows the later fallbacks.
    let template_ok = |template: &str, max: usize, flag: bool| {
        unescaped(template, max)
            && parse_tool_template(template).is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| matches!(p, ToolTemplatePart::Arg { .. }))
                    && parts.iter().all(|p| {
                        flag || !matches!(
                            p,
                            ToolTemplatePart::Arg {
                                format: ToolTemplateFormat::Flag,
                                ..
                            }
                        )
                    })
            })
    };
    for (title, decl) in presentations {
        let field = format!("agent_integrations[{i}].profile.tool_presentations.{title:?}");
        check(
            decl.icon.as_deref().is_none_or(|icon| {
                icon.len() <= TOOL_PRESENTATION_ICON_MAX && lucide_icon_name_ok(icon)
            }),
            format!(
                "{field}.icon must be a lucide kebab-case icon name of at most \
                 {TOOL_PRESENTATION_ICON_MAX} bytes"
            ),
        );
        check(
            decl.label
                .as_deref()
                .is_none_or(|label| text_ok(label, TOOL_PRESENTATION_LABEL_MAX)),
            format!("{field}.label must be 1..={TOOL_PRESENTATION_LABEL_MAX} printable characters"),
        );
        check(
            decl.primary_args.len() <= TOOL_PRESENTATION_PRIMARY_ARGS_MAX
                && profile_list_ok(&decl.primary_args, |arg| {
                    arg.len() <= TOOL_PRESENTATION_PRIMARY_ARG_MAX
                }),
            format!(
                "{field}.primary_args must hold at most {TOOL_PRESENTATION_PRIMARY_ARGS_MAX} \
                 unique, nonempty printable names of at most {TOOL_PRESENTATION_PRIMARY_ARG_MAX} \
                 bytes"
            ),
        );
        check(
            decl.chips.len() <= TOOL_PRESENTATION_CHIPS_MAX
                && decl
                    .chips
                    .iter()
                    .all(|chip| text_ok(chip, TOOL_PRESENTATION_CHIP_MAX)),
            format!(
                "{field}.chips must hold at most {TOOL_PRESENTATION_CHIPS_MAX} chips of \
                 1..={TOOL_PRESENTATION_CHIP_MAX} printable characters"
            ),
        );
        check(
            decl.primary_templates.len() <= TOOL_PRESENTATION_PRIMARY_TEMPLATES_MAX
                && profile_list_ok(&decl.primary_templates, |t| {
                    template_ok(t, TOOL_PRESENTATION_PRIMARY_TEMPLATE_MAX, false)
                }),
            format!(
                "{field}.primary_templates must hold at most \
                 {TOOL_PRESENTATION_PRIMARY_TEMPLATES_MAX} unique templates of at most \
                 {TOOL_PRESENTATION_PRIMARY_TEMPLATE_MAX} bytes without '\"' or '\\', each \
                 with a {{arg}}, {{arg:duration}} or {{arg:duration_ms}} placeholder"
            ),
        );
        check(
            decl.fallback_primary.as_deref().is_none_or(|text| {
                text_ok(text, TOOL_PRESENTATION_FALLBACK_PRIMARY_MAX)
                    && unescaped(text, TOOL_PRESENTATION_FALLBACK_PRIMARY_MAX)
            }),
            format!(
                "{field}.fallback_primary must be 1..={TOOL_PRESENTATION_FALLBACK_PRIMARY_MAX} \
                 printable bytes without '\"' or '\\'"
            ),
        );
        check(
            decl.chip_templates.len() <= TOOL_PRESENTATION_CHIP_TEMPLATES_MAX
                && profile_list_ok(&decl.chip_templates, |t| {
                    template_ok(t, TOOL_PRESENTATION_CHIP_TEMPLATE_MAX, true)
                }),
            format!(
                "{field}.chip_templates must hold at most {TOOL_PRESENTATION_CHIP_TEMPLATES_MAX} \
                 unique templates of at most {TOOL_PRESENTATION_CHIP_TEMPLATE_MAX} bytes without \
                 '\"' or '\\', each with a {{arg}}, {{arg:duration}}, {{arg:duration_ms}} or \
                 {{arg:flag}} placeholder"
            ),
        );
        check(
            decl.omit_args.len() <= TOOL_PRESENTATION_OMIT_ARGS_MAX
                && profile_list_ok(&decl.omit_args, |arg| {
                    unescaped(arg, TOOL_PRESENTATION_OMIT_ARG_MAX)
                }),
            format!(
                "{field}.omit_args must hold at most {TOOL_PRESENTATION_OMIT_ARGS_MAX} unique, \
                 nonempty printable names of at most {TOOL_PRESENTATION_OMIT_ARG_MAX} bytes \
                 without '\"' or '\\'"
            ),
        );
    }
}

fn validate_agent_profile(
    i: usize,
    profile: &crate::agent_integration::AgentProfileDeclaration,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        AGENT_FREE_TEXT_LABELS_MAX, AGENT_FREE_TEXT_SELECTED_MAX, AGENT_MCP_TITLE_SEPARATOR_MAX,
        AGENT_PROFILE_ALIASES_MAX, AGENT_PROFILE_ALIAS_MAX, AGENT_PROFILE_LIST_MAX,
        AGENT_PROFILE_MODE_ID_MAX, AGENT_PROFILE_REGEX_MAX, AGENT_PROFILE_REGEX_SIZE_MAX,
        AGENT_PROFILE_STRING_MAX,
    };
    const AGENT_PROFILE_REGEX_QUANTIFIER_MAX: usize = 2;
    let cards = &profile.card_aliases;
    let titles = &profile.special_titles;
    let lists: [(&str, &[String]); 12] = [
        ("parent_meta_namespaces", &profile.parent_meta_namespaces),
        ("subagent_tool_names", &profile.subagent_tool_names),
        ("mcp_prefixes", &profile.mcp_prefixes),
        ("card_aliases.execute", &cards.execute),
        ("card_aliases.read", &cards.read),
        ("card_aliases.edit", &cards.edit),
        ("card_aliases.delete", &cards.delete),
        ("card_aliases.search", &cards.search),
        ("card_aliases.fetch", &cards.fetch),
        ("card_aliases.think", &cards.think),
        ("special_titles.skill_names", &titles.skill_names),
        ("special_titles.workflow_names", &titles.workflow_names),
    ];
    for (field, values) in lists {
        check(
            profile_list_ok(values, |_| true),
            format!(
                "agent_integrations[{i}].profile.{field} must hold at most {AGENT_PROFILE_LIST_MAX} \
                 unique, nonempty printable strings of at most {AGENT_PROFILE_STRING_MAX} bytes"
            ),
        );
    }
    for (field, aliases) in [
        ("clear_aliases", &profile.clear_aliases),
        ("compact_aliases", &profile.compact_aliases),
    ] {
        check(
            aliases.len() <= AGENT_PROFILE_ALIASES_MAX && profile_list_ok(aliases, alias_ok),
            format!(
                "agent_integrations[{i}].profile.{field} must hold at most {AGENT_PROFILE_ALIASES_MAX} \
                 unique `/` commands of 2..={AGENT_PROFILE_ALIAS_MAX} bytes, each `/` then ASCII \
                 letters, digits, `-` or `_`"
            ),
        );
    }
    check(
        !profile
            .clear_aliases
            .iter()
            .any(|alias| profile.compact_aliases.contains(alias)),
        format!(
            "agent_integrations[{i}].profile.clear_aliases and compact_aliases must not overlap"
        ),
    );
    if let Some(mode) = &profile.yolo_mode_id {
        check(
            !mode.is_empty()
                && mode.len() <= AGENT_PROFILE_MODE_ID_MAX
                && mode
                    .chars()
                    .all(|c| declaration_character_ok(c) && !c.is_whitespace()),
            format!(
                "agent_integrations[{i}].profile.yolo_mode_id must be one printable token of \
                 1..={AGENT_PROFILE_MODE_ID_MAX} bytes"
            ),
        );
    }
    if let Some(separator) = &profile.mcp_title_separator {
        let len = separator.chars().count();
        check(
            (1..=AGENT_MCP_TITLE_SEPARATOR_MAX).contains(&len)
                && separator.chars().all(|c| {
                    declaration_character_ok(c)
                        && !c.is_alphanumeric()
                        && !matches!(c, '_' | '-' | '.')
                })
                && !separator.chars().all(char::is_whitespace),
            format!(
                "agent_integrations[{i}].profile.mcp_title_separator must be \
                 1..={AGENT_MCP_TITLE_SEPARATOR_MAX} printable characters, not all whitespace, \
                 with no letter, digit, `_`, `-` or `.`"
            ),
        );
    }
    if let Some(options) = &profile.free_text_options {
        let selected = options.selected.chars().count();
        check(
            (1..=AGENT_FREE_TEXT_SELECTED_MAX).contains(&selected)
                && options
                    .selected
                    .chars()
                    .all(|c| declaration_character_ok(c) && !c.is_whitespace()),
            format!(
                "agent_integrations[{i}].profile.free_text_options.selected must be \
                 1..={AGENT_FREE_TEXT_SELECTED_MAX} printable characters without whitespace"
            ),
        );
        check(
            !options.labels.is_empty()
                && options.labels.len() <= AGENT_FREE_TEXT_LABELS_MAX
                && profile_list_ok(&options.labels, |label| label.trim() == label),
            format!(
                "agent_integrations[{i}].profile.free_text_options.labels must hold \
                 1..={AGENT_FREE_TEXT_LABELS_MAX} unique, nonempty printable strings without leading \
                 or trailing whitespace, of at most {AGENT_PROFILE_STRING_MAX} bytes"
            ),
        );
    }
    validate_tool_presentations(i, &profile.tool_presentations, check);
    if let Some(pattern) = &profile.memory_path_regex {
        let ok = !pattern.is_empty()
            && pattern.len() <= AGENT_PROFILE_REGEX_MAX
            && pattern.is_ascii()
            && pattern.chars().all(declaration_character_ok)
            && regex::RegexBuilder::new(pattern)
                .size_limit(AGENT_PROFILE_REGEX_SIZE_MAX)
                .build()
                .is_ok();
        check(
            ok,
            format!(
                "agent_integrations[{i}].profile.memory_path_regex must be a printable ASCII regex of \
                 1..={AGENT_PROFILE_REGEX_MAX} bytes that compiles"
            ),
        );
        if pattern.len() <= AGENT_PROFILE_REGEX_MAX {
            check(
                !has_nested_quantifier(pattern),
                format!(
                    "agent_integrations[{i}].profile.memory_path_regex must not repeat a group that \
                     holds a quantifier or an alternation"
                ),
            );
            let (quantifiers, stacked) = quantifier_stats(pattern);
            check(
                !stacked,
                format!(
                    "agent_integrations[{i}].profile.memory_path_regex must not stack a second \
                     quantifier on one atom (`a+*`, `a{{2}}+`)"
                ),
            );
            check(
                quantifiers <= AGENT_PROFILE_REGEX_QUANTIFIER_MAX,
                format!(
                    "agent_integrations[{i}].profile.memory_path_regex must have at most \
                     {AGENT_PROFILE_REGEX_QUANTIFIER_MAX} quantifiers (`*`, `+`, `?`, `{{n}}`, `{{n,}}`, \
                     `{{n,m}}`)"
                ),
            );
            check(
                !has_rust_only_regex_syntax(pattern),
                format!(
                    "agent_integrations[{i}].profile.memory_path_regex must not use `(?` groups other \
                     than `(?:`, or Rust-only escapes (`\\A`, `\\z`, `\\Z`, `\\p`, `\\P`, `\\x{{`, \
                     `\\u{{`), the Unicode-aware `\\d`, `\\s`, `\\w` and `\\b`, or a `]` first in a bracket class, which browsers do not read the same"
                ),
            );
        }
    }
    if let Some(banner) = &profile.startup_banner {
        let pattern_ok = |pattern: &String| {
            !pattern.is_empty()
                && pattern.len() <= AGENT_PROFILE_REGEX_MAX
                && pattern.chars().all(declaration_character_ok)
        };
        let lines_ok = (1..=AGENT_PROFILE_LIST_MAX).contains(&banner.lines.len())
            && banner.lines.iter().all(pattern_ok);
        let gate_ok = banner.gate.iter().all(pattern_ok);
        check(
            lines_ok,
            format!(
                "agent_integrations[{i}].profile.startup_banner.lines must hold \
                 1..={AGENT_PROFILE_LIST_MAX} nonempty printable regexes of at most \
                 {AGENT_PROFILE_REGEX_MAX} bytes"
            ),
        );
        check(
            gate_ok,
            format!(
                "agent_integrations[{i}].profile.startup_banner.gate must be a nonempty printable \
                 regex of at most {AGENT_PROFILE_REGEX_MAX} bytes"
            ),
        );
        if lines_ok && gate_ok {
            if let Err(field) = banner.matcher() {
                let invalid = banner
                    .gate
                    .iter()
                    .chain(&banner.lines)
                    .find_map(|pattern| Some((pattern, regex::Regex::new(pattern).err()?)));
                let problem = match invalid {
                    Some((pattern, error)) => {
                        let error = error.to_string();
                        let reason = error.lines().last().unwrap_or_default();
                        format!("has an invalid pattern `{pattern}`: {reason}")
                    }
                    None => "must compile within 1 MiB".to_string(),
                };
                check(
                    false,
                    format!("agent_integrations[{i}].profile.startup_banner.{field} {problem}"),
                );
            }
        }
    }
    validate_agent_help(i, profile, check);
}

/// The sign-in steps and startup error hints the dashboard shows the user.
fn validate_agent_help(
    i: usize,
    profile: &crate::agent_integration::AgentProfileDeclaration,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        valid_env_key, AGENT_PROFILE_COMMAND_MAX, AGENT_PROFILE_STRING_MAX,
        AGENT_STARTUP_ERROR_HINTS_MAX, AGENT_STARTUP_ERROR_HINT_BODY_MAX,
        AGENT_STARTUP_ERROR_HINT_MATCH_MIN,
    };
    let text_ok = |value: &str, max: usize| {
        !value.trim().is_empty()
            && value.len() <= max
            && value.chars().all(declaration_character_ok)
    };
    if let Some(sign_in) = &profile.sign_in {
        for (field, command) in [
            ("command", Some(&sign_in.command)),
            ("sandbox_command", sign_in.sandbox_command.as_ref()),
        ] {
            if let Some(command) = command {
                check(
                    text_ok(command, AGENT_PROFILE_COMMAND_MAX),
                    format!(
                        "agent_integrations[{i}].profile.sign_in.{field} must be 1..={AGENT_PROFILE_COMMAND_MAX} \
                         printable bytes"
                    ),
                );
            }
        }
        check(
            sign_in.api_key_env.len() <= AGENT_PROFILE_STRING_MAX
                && valid_env_key(&sign_in.api_key_env),
            format!(
                "agent_integrations[{i}].profile.sign_in.api_key_env must be an environment \
                 variable name of at most {AGENT_PROFILE_STRING_MAX} bytes"
            ),
        );
    }
    let hints = &profile.startup_error_hints;
    check(
        hints.len() <= AGENT_STARTUP_ERROR_HINTS_MAX,
        format!(
            "agent_integrations[{i}].profile.startup_error_hints must hold at most \
             {AGENT_STARTUP_ERROR_HINTS_MAX} hints"
        ),
    );
    for (h, hint) in hints.iter().enumerate() {
        let at = format!("agent_integrations[{i}].profile.startup_error_hints[{h}]");
        check(
            text_ok(&hint.pattern, AGENT_PROFILE_STRING_MAX)
                && hint.pattern.trim().len() >= AGENT_STARTUP_ERROR_HINT_MATCH_MIN,
            format!(
                "{at}.match must be {AGENT_STARTUP_ERROR_HINT_MATCH_MIN}..={AGENT_PROFILE_STRING_MAX} printable bytes"
            ),
        );
        check(
            text_ok(&hint.title, AGENT_PROFILE_STRING_MAX),
            format!("{at}.title must be 1..={AGENT_PROFILE_STRING_MAX} printable bytes"),
        );
        check(
            text_ok(&hint.body, AGENT_STARTUP_ERROR_HINT_BODY_MAX),
            format!("{at}.body must be 1..={AGENT_STARTUP_ERROR_HINT_BODY_MAX} printable bytes"),
        );
        if let Some(url) = &hint.docs_url {
            check(
                url.len() <= AGENT_PROFILE_COMMAND_MAX
                    && url.strip_prefix("https://").is_some_and(|rest| {
                        !rest.is_empty() && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
                    }),
                format!(
                    "{at}.docs_url must be an https:// URL of at most {AGENT_PROFILE_COMMAND_MAX} bytes \
                     without whitespace"
                ),
            );
        }
    }
}

fn declaration_text_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= crate::agent_integration::AGENT_HOOK_STRING_MAX
        && value.chars().all(declaration_character_ok)
}

fn validate_agent_hooks(
    i: usize,
    hooks: &crate::agent_integration::AgentHooksDeclaration,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{AGENT_HOOK_EVENTS, AGENT_HOOK_EVENTS_MAX};
    if hooks
        .events
        .iter()
        .any(|event| event.identity_field.is_some())
    {
        // The executable names the identity hook's publisher guard; a name the guard
        // cannot carry would silently lose it.
        let bare = integration
            .command
            .as_deref()
            .and_then(crate::agent_integration::launch_prefix)
            .and_then(|(words, _)| words.last().copied())
            .is_some_and(|program| {
                !program.is_empty()
                    && program
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            });
        check(
            bare,
            format!(
                "agent_integrations[{i}].hooks with an identity_field need a command whose \
                 executable is a bare name of letters, digits, `.`, `_` and `-`"
            ),
        );
    }
    check(
        declaration_rel_path_ok(&hooks.settings_rel_path)
            && hooks.settings_rel_path.contains('/')
            && hooks.settings_rel_path.ends_with(".json"),
        format!(
            "agent_integrations[{i}].hooks.settings_rel_path must be a relative `.json` file \
             inside a directory, such as \".example/settings.json\", without `..`"
        ),
    );
    if let Some(var) = &hooks.config_dir_env_var {
        validate_config_dir_var(i, "hooks", var, integration, check);
    }
    check(
        (1..=AGENT_HOOK_EVENTS_MAX).contains(&hooks.events.len()),
        format!(
            "agent_integrations[{i}].hooks.events must hold 1..={AGENT_HOOK_EVENTS_MAX} events"
        ),
    );
    let mut seen = std::collections::HashSet::new();
    for (j, event) in hooks.events.iter().enumerate() {
        check(
            AGENT_HOOK_EVENTS.contains(&event.event.as_str()),
            format!(
                "agent_integrations[{i}].hooks.events[{j}].event must be one of {AGENT_HOOK_EVENTS:?}"
            ),
        );
        check(
            event.status.is_some() || event.identity_field.is_some(),
            format!(
                "agent_integrations[{i}].hooks.events[{j}] needs a status or an identity_field"
            ),
        );
        check(
            event.matcher.as_deref().is_none_or(declaration_text_ok),
            format!("agent_integrations[{i}].hooks.events[{j}].matcher must be 1..=256 printable characters"),
        );
        check(
            seen.insert((event.event.as_str(), event.matcher.as_deref())),
            format!("agent_integrations[{i}].hooks.events[{j}] repeats an event and matcher"),
        );
        check(
            event.waiting_tools.len() <= AGENT_HOOK_EVENTS_MAX
                && event.waiting_tools.iter().all(|tool| declaration_word_ok(tool) && tool.len() <= 128),
            format!("agent_integrations[{i}].hooks.events[{j}].waiting_tools must be at most 32 plain tool names"),
        );
        // The tool gate matches `tool_name`, which a named-groups agent does not send.
        check(
            hooks.format != crate::agent_integration::AgentHookFormat::JsonNamedGroups
                || event.waiting_tools.is_empty(),
            format!("agent_integrations[{i}].hooks.events[{j}].waiting_tools is not supported with json_named_groups"),
        );
    }
}

fn validate_agent_trust(
    i: usize,
    trust: &crate::agent_integration::AgentTrustDeclaration,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        parse_trust_pointer, AgentTrustLocation, AgentTrustValue, TrustPointer,
    };
    let home = trust.location == AgentTrustLocation::Home;
    check(
        declaration_rel_path_ok(&trust.file)
            && (home || !trust.file.contains('/'))
            && trust.file.ends_with(".json"),
        format!(
            "agent_integrations[{i}].trust.file must be a single `.json` file name, or with \
             location = \"home\" a relative `.json` path without `..`"
        ),
    );
    check(
        !home || trust.config_dir_env_var.is_none(),
        format!(
            "agent_integrations[{i}].trust.config_dir_env_var is not supported with location = \"home\""
        ),
    );
    if let Some(var) = &trust.config_dir_env_var {
        validate_config_dir_var(i, "trust", var, integration, check);
    }
    let pointer = parse_trust_pointer(&trust.pointer);
    check(
        pointer.is_some(),
        format!(
            "agent_integrations[{i}].trust.pointer must be an absolute pointer such as \
             \"/projects/{{path}}/trusted\" with exactly one `{{path}}` segment, or one ending \
             in `/-` that appends to a list, and no empty or numeric segments"
        ),
    );
    if matches!(pointer, Some(TrustPointer::Append(_))) {
        check(
            trust.value == AgentTrustValue::String("{path}".to_string()),
            format!(
                "agent_integrations[{i}].trust.value must be \"{{path}}\" with a pointer ending in `/-`"
            ),
        );
    }
    if let AgentTrustValue::String(value) = &trust.value {
        check(
            declaration_text_ok(value),
            format!("agent_integrations[{i}].trust.value must be 1..=256 printable characters"),
        );
    }
}

const ACP_ID_MAX: usize = 64;
const ACP_NAME_LIST_MAX: usize = 64;
const ACP_ADAPTER_ARGS_MAX: usize = 32;
/// Longest declaration value, in bytes.
const DECLARATION_VALUE_MAX: usize = 4096;

fn acp_id_ok(id: &str) -> bool {
    (1..=ACP_ID_MAX).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
}

fn acp_env_name_ok(name: &str) -> bool {
    name.len() <= 128
        && crate::agent_integration::valid_env_key(name)
        && !crate::agent_integration::acp_env_denied(name)
}

/// A command looked up on PATH: no path separator, placeholder, whitespace or leading `-`.
fn acp_cli_binary_ok(binary: &str) -> bool {
    (1..=128).contains(&binary.len())
        && !binary.starts_with('-')
        && !binary.contains(['/', '\\'])
        && !binary.contains("${")
        && binary
            .chars()
            .all(|c| !c.is_whitespace() && declaration_character_ok(c))
}

/// An npm package name: an optional `@scope/` then a name, each made of URL-safe characters
/// and not starting with `.` or `_`.
fn acp_package_name_ok(package: &str) -> bool {
    let segment_ok = |segment: &str| {
        !segment.starts_with(['.', '_'])
            && !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'))
    };
    match package.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| segment_ok(scope) && segment_ok(name)),
        None => segment_ok(package),
    }
}

/// A release asset or target name: one nonblank segment of printable characters.
fn acp_asset_name_ok(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.contains(['/', '\\'])
        && name
            .chars()
            .all(|c| !c.is_whitespace() && declaration_character_ok(c))
}

fn validate_acp_declaration(
    i: usize,
    acp: &crate::agent_integration::AcpDeclaration,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        ACP_PRIMITIVE_SCHEMA_MIN_VERSION, ACP_PRIMITIVE_SCHEMA_VERSION, ACP_PROXY_PROTOCOL_VERSION,
        ACP_STEERING_CAPABILITY, AGENT_DISPLAY_NAME_MAX,
    };
    let at = format!("agent_integrations[{i}].acp");
    check(
        acp_id_ok(&acp.id),
        format!("{at}.id must be 1..={ACP_ID_MAX} lowercase letters, digits, `-` or `_`"),
    );
    let mut seen = std::collections::HashSet::new();
    for alias in &acp.aliases {
        check(
            acp_id_ok(alias) && *alias != acp.id && seen.insert(alias.as_str()),
            format!("{at}.aliases entry {alias:?} must be a valid id that is unique and differs from id"),
        );
    }
    check(
        acp.aliases.len() <= ACP_NAME_LIST_MAX,
        format!("{at}.aliases must have at most {ACP_NAME_LIST_MAX} entries"),
    );
    let name = &acp.display_name;
    check(
        !name.is_empty()
            && name.chars().count() <= AGENT_DISPLAY_NAME_MAX
            && name.trim() == name
            && name.chars().all(declaration_character_ok),
        format!(
            "{at}.display_name must be 1..={AGENT_DISPLAY_NAME_MAX} printable characters without surrounding whitespace"
        ),
    );
    check(
        declaration_rel_path_ok(&acp.proxy.command),
        format!("{at}.proxy.command must be a plugin-relative path without `..`"),
    );
    check(
        acp.proxy.protocol_version == ACP_PROXY_PROTOCOL_VERSION,
        format!("{at}.proxy.protocol_version must be {ACP_PROXY_PROTOCOL_VERSION}"),
    );
    check(
        (ACP_PRIMITIVE_SCHEMA_MIN_VERSION..=ACP_PRIMITIVE_SCHEMA_VERSION)
            .contains(&acp.proxy.primitive_schema_version),
        format!(
            "{at}.proxy.primitive_schema_version must be {ACP_PRIMITIVE_SCHEMA_MIN_VERSION} to \
             {ACP_PRIMITIVE_SCHEMA_VERSION}"
        ),
    );
    check(
        acp.adapter_args.len() <= ACP_ADAPTER_ARGS_MAX
            && acp
                .adapter_args
                .iter()
                .all(|arg| !arg.is_empty() && declaration_value_ok(arg)),
        format!(
            "{at}.adapter_args must hold at most {ACP_ADAPTER_ARGS_MAX} nonempty printable arguments of at most {DECLARATION_VALUE_MAX} bytes"
        ),
    );
    if let Some(adapter) = &acp.adapter {
        check(
            acp_package_name_ok(&adapter.upstream_package)
                && adapter.upstream_package.len() <= 214
                && adapter
                    .upstream_package
                    .chars()
                    .all(declaration_character_ok),
            format!(
                "{at}.adapter.upstream_package must be a package name like `name` or `@scope/name`"
            ),
        );
        check(
            semver::Version::parse(&adapter.upstream_pin).is_ok(),
            format!("{at}.adapter.upstream_pin must be an exact semver version, not a range"),
        );
        check(
            declaration_rel_path_ok(&adapter.package_dir),
            format!("{at}.adapter.package_dir must be a plugin-relative path without `..`"),
        );
        if let Some(cli) = &adapter.agent_cli {
            check(
                acp_cli_binary_ok(&cli.binary),
                format!("{at}.adapter.agent_cli.binary must be a bare command name"),
            );
            check(
                acp_env_name_ok(&cli.env),
                format!(
                    "{at}.adapter.agent_cli.env must be a valid variable name that the host does not reserve"
                ),
            );
            check(
                cli.display_name.as_deref().is_none_or(|n| {
                    !n.is_empty()
                        && n.chars().count() <= AGENT_DISPLAY_NAME_MAX
                        && n.trim() == n
                        && n.chars().all(declaration_character_ok)
                }),
                format!(
                    "{at}.adapter.agent_cli.display_name must be 1..={AGENT_DISPLAY_NAME_MAX} printable characters without surrounding whitespace"
                ),
            );
        }
        if let Some(binary) = &adapter.binary {
            check(
                !binary.assets.is_empty()
                    && binary.assets.iter().all(|(target, asset)| {
                        acp_asset_name_ok(target) && acp_asset_name_ok(asset)
                    }),
                format!(
                    "{at}.adapter.binary.assets must map target triples to nonblank asset names"
                ),
            );
        }
    }
    let allowlist = &acp.env.allowlist;
    check(
        allowlist.len() <= ACP_NAME_LIST_MAX && allowlist.iter().all(|n| acp_env_name_ok(n)),
        format!(
            "{at}.env.allowlist must hold at most {ACP_NAME_LIST_MAX} exact variable names like EXAMPLE_API_KEY, none that the host reserves"
        ),
    );
    check(
        acp.env.host_only.iter().all(|n| allowlist.contains(n)),
        format!("{at}.env.host_only must be a subset of env.allowlist"),
    );
    check(
        acp.env.defaults.len() <= ACP_NAME_LIST_MAX
            && acp
                .env
                .defaults
                .iter()
                .all(|(k, v)| acp_env_name_ok(k) && declaration_value_ok(v)),
        format!("{at}.env.defaults must map valid variable names to printable values"),
    );
    if let Some(compat) = &acp.compat {
        check(
            compat.expected_agent_name.as_deref().is_none_or(|n| {
                !n.trim().is_empty() && n.len() <= 128 && n.chars().all(declaration_character_ok)
            }),
            format!("{at}.compat.expected_agent_name must be nonblank"),
        );
        let versions = compat
            .min_version
            .iter()
            .chain(compat.capability_min_versions.values());
        check(
            versions
                .into_iter()
                .all(|v| semver::Version::parse(v).is_ok())
                && compat.capability_min_versions.keys().all(|k| k == ACP_STEERING_CAPABILITY),
            format!(
                "{at}.compat versions must be semver versions and the only capability_min_versions key is `{ACP_STEERING_CAPABILITY}`"
            ),
        );
    }
    let mut modes = std::collections::HashSet::new();
    for mode in &acp.profile.modes {
        check(
            !mode.id.is_empty()
                && mode.id.len() <= 128
                && mode.id.chars().all(declaration_character_ok)
                && modes.insert(mode.id.as_str()),
            format!(
                "{at}.profile.modes id {:?} must be nonempty and unique",
                mode.id
            ),
        );
    }
    if let Some(initial) = &acp.profile.initial_mode {
        check(
            modes.contains(initial.as_str()),
            format!("{at}.profile.initial_mode {initial:?} must name a declared profile.modes id"),
        );
    }
}

/// A companion extension names readable files under its own config directory,
/// and nothing outside it.
fn validate_agent_extension(
    i: usize,
    extension: &crate::agent_integration::AgentExtensionDeclaration,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{AGENT_EXTENSION_FILES_MAX, AGENT_EXTENSION_PATH_MAX};
    check(
        declaration_rel_path_ok(&extension.config_dir)
            && extension.config_dir.len() <= AGENT_EXTENSION_PATH_MAX,
        format!(
            "agent_integrations[{i}].extension.config_dir must be a relative directory inside the home directory"
        ),
    );
    if let Some(var) = &extension.config_dir_env_var {
        check(
            declaration_config_dir_var_ok(var),
            format!(
                "agent_integrations[{i}].extension.config_dir_env_var must be an environment variable name that relocates a directory"
            ),
        );
        check(
            !integration
                .launch
                .as_ref()
                .is_some_and(|launch| launch.env.contains_key(var)),
            format!(
                "agent_integrations[{i}].extension.config_dir_env_var must not also be a launch.env key"
            ),
        );
    }
    check(
        (1..=AGENT_EXTENSION_FILES_MAX).contains(&extension.files.len()),
        format!(
            "agent_integrations[{i}].extension.files must declare 1 to {AGENT_EXTENSION_FILES_MAX} files"
        ),
    );
    for (j, file) in extension.files.iter().enumerate() {
        for (field, path) in [("source", &file.source), ("target", &file.target)] {
            check(
                declaration_rel_path_ok(path) && path.len() <= AGENT_EXTENSION_PATH_MAX,
                format!(
                    "agent_integrations[{i}].extension.files[{j}].{field} must be a relative path with no `.` or `..` segment"
                ),
            );
        }
        let nested = |outer: &str, inner: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        check(
            !extension.files[..j].iter().any(|earlier| {
                earlier.target.eq_ignore_ascii_case(&file.target)
                    || nested(&earlier.target, &file.target)
                    || nested(&file.target, &earlier.target)
            }),
            format!(
                "agent_integrations[{i}].extension.files[{j}].target must be unique and must not contain or alias another target"
            ),
        );
    }
}

/// A store names a directory under the home and a variable that relocates it.
fn validate_agent_store(
    i: usize,
    store: &crate::agent_integration::AgentStoreDeclaration,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    check(
        declaration_config_dir_var_ok(&store.config_dir_env),
        format!(
            "agent_integrations[{i}].store.config_dir_env must be a non-credential environment variable name"
        ),
    );
    check(
        !integration
            .launch
            .as_ref()
            .is_some_and(|launch| launch.env.contains_key(&store.config_dir_env)),
        format!("agent_integrations[{i}].store.config_dir_env must not also be a launch.env key"),
    );
    check(
        declaration_rel_path_ok(&store.default_dir),
        format!(
            "agent_integrations[{i}].store.default_dir must be a relative directory inside the home directory"
        ),
    );
    check(
        store.pin_per_conversation,
        format!(
            "agent_integrations[{i}].store.pin_per_conversation must be true; the host has no unpinned store route"
        ),
    );
    check(
        store.transcript.is_none()
            || store.transcript_layout().is_some_and(|layout| {
                declaration_rel_path_ok(layout.directory)
                    && !layout.directory.contains(['{', '}'])
                    && layout.suffix.starts_with('.')
                    && layout.suffix.len() <= 32
                    && !layout
                        .suffix
                        .contains(|c: char| c.is_control() || matches!(c, '/' | '{' | '}'))
            }),
        format!("agent_integrations[{i}].store.transcript must be <dir>/{{cwd}}/{{id}}<suffix>"),
    );
}

/// Sandbox mounts name plain relative paths and host-owned seeds, so a plugin
/// cannot reach outside the home directory or plant credential content.
fn validate_agent_sandbox_mounts(
    i: usize,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{AGENT_SANDBOX_LIST_MAX, AGENT_SANDBOX_MOUNTS_MAX};
    let mounts = &integration.sandbox_mounts;
    check(
        mounts.len() <= AGENT_SANDBOX_MOUNTS_MAX,
        format!("agent_integrations[{i}].sandbox_mounts must declare at most {AGENT_SANDBOX_MOUNTS_MAX} rows"),
    );
    for (j, mount) in mounts.iter().enumerate() {
        let at = format!("agent_integrations[{i}].sandbox_mounts[{j}]");
        for (field, dir) in [
            ("host_dir", &mount.host_dir),
            ("container_dir", &mount.container_dir),
        ] {
            check(
                declaration_rel_path_ok(dir) && dir.is_ascii(),
                format!(
                    "{at}.{field} must be an ASCII relative directory with no `.` or `..` segment"
                ),
            );
        }
        check(
            !mounts[..j]
                .iter()
                .any(|earlier| earlier.container_dir == mount.container_dir)
                && !mounts[..j]
                    .iter()
                    .any(|earlier| earlier.host_dir == mount.host_dir),
            format!("{at}.host_dir and container_dir must each be unique among the rows"),
        );
        if let Some(var) = &mount.config_dir_env_var {
            validate_config_dir_var(i, &format!("sandbox_mounts[{j}]"), var, integration, check);
            check(
                integration
                    .launch
                    .as_ref()
                    .and_then(|launch| launch.container_env.get(var))
                    .is_some_and(|dir| *dir == format!("/root/{}", mount.container_dir)),
                format!("{at}.config_dir_env_var must name a launch.container_env key whose value is /root/<container_dir>"),
            );
        }
        let lists: [(&str, &Vec<String>, bool); 6] = [
            ("copy_files", &mount.copy_files, false),
            ("copy_dirs", &mount.copy_dirs, false),
            ("preserve_files", &mount.preserve_files, false),
            ("native_state", &mount.native_state, true),
            ("host_process_markers", &mount.host_process_markers, false),
            ("follow_imports_in", &mount.follow_imports_in, false),
        ];
        for (field, list, glob) in lists {
            check(
                list.len() <= AGENT_SANDBOX_LIST_MAX,
                format!("{at}.{field} must hold at most {AGENT_SANDBOX_LIST_MAX} entries"),
            );
            for entry in list {
                let plain =
                    !entry.contains("**") && !entry.contains(['?', '[', ']', '{', '}', '!']);
                let wild = glob || !entry.contains('*');
                check(
                    declaration_rel_path_ok(entry) && plain && wild,
                    format!("{at}.{field} entry {entry:?} must be a relative path with no `.` or `..` segment{}", if glob { " and only `*` wildcards" } else { " and no wildcard" }),
                );
                check(
                    entry.is_ascii(),
                    format!("{at}.{field} entry {entry:?} must be ASCII"),
                );
            }
        }
        check(
            mount.copy_files.iter().all(|file| {
                mount
                    .copy_dirs
                    .iter()
                    .all(|dir| file != dir && !file.starts_with(&format!("{dir}/")))
            }),
            format!("{at}.copy_files entries must not equal or sit under a copy_dirs entry"),
        );
        check(
            mount
                .host_process_markers
                .iter()
                .all(|marker| !marker.contains('/')),
            format!("{at}.host_process_markers entries must be a single file name"),
        );
        check(
            mount
                .preserve_files
                .iter()
                .all(|file| mount.copy_files.contains(file)),
            format!("{at}.preserve_files must be a subset of copy_files"),
        );
        check(
            mount.follow_imports_in.iter().all(|file| {
                mount.copy_files.contains(file) && !mount.preserve_files.contains(file)
            }),
            format!(
                "{at}.follow_imports_in entries must be in copy_files and not in preserve_files"
            ),
        );
        for (k, seed) in mount.home_seed_files.iter().enumerate() {
            check(
                seed.name == seed.seed.file_name()
                    && !mount.home_seed_files[..k].iter().any(|earlier| earlier.name == seed.name),
                format!("{at}.home_seed_files[{k}].name must be unique and the seed's own file name ({})", seed.seed.file_name()),
            );
        }
        check(
            mount.home_seed_files.len() <= AGENT_SANDBOX_LIST_MAX,
            format!("{at}.home_seed_files must hold at most {AGENT_SANDBOX_LIST_MAX} entries"),
        );
    }
}

fn validate_agent_declaration(
    i: usize,
    integration: &crate::agent_integration::AgentIntegrationContribution,
    api_version: u32,
    status_integration: bool,
    worker_runtime: bool,
    check: &mut impl FnMut(bool, String),
) {
    use crate::agent_integration::{
        AgentCaptureContext, AgentKeyDeclaration, AgentResumeDeclaration, AgentYoloDeclaration,
        SESSION_ID_TIMEOUT_MS_MAX, SESSION_ID_TIMEOUT_MS_MIN,
    };
    if let Some(session_id) = &integration.session_id {
        check(
            declaration_method_ok(&session_id.method),
            format!(
                "agent_integrations[{i}].session_id.method must be a worker RPC method name like \
                 \"omp.session_id\""
            ),
        );
        if let Some(method) = &session_id.launch_method {
            check(
                declaration_method_ok(method),
                format!(
                    "agent_integrations[{i}].session_id.launch_method must be a worker RPC method \
                     name like \"omp.session_id.launch\""
                ),
            );
        }
        check(
            (SESSION_ID_TIMEOUT_MS_MIN..=SESSION_ID_TIMEOUT_MS_MAX).contains(&session_id.timeout_ms),
            format!(
                "agent_integrations[{i}].session_id.timeout_ms must be {SESSION_ID_TIMEOUT_MS_MIN}..={SESSION_ID_TIMEOUT_MS_MAX}"
            ),
        );
        check(
            worker_runtime,
            format!("agent_integrations[{i}].session_id requires the plugin to declare a [runtime] worker"),
        );
    }
    if integration.launch.is_none()
        && integration.detection.is_none()
        && integration.reply_fallback.is_none()
        && integration.session_id.is_none()
        && integration.hooks.is_none()
        && integration.trust.is_none()
        && integration.extension.is_none()
        && integration.sandbox_mounts.is_empty()
        && integration.store.is_none()
    {
        return;
    }
    check(
        integration
            .command
            .as_ref()
            .is_some_and(|command| !command.trim().is_empty()),
        format!("agent_integrations[{i}] declarations require a non-blank command"),
    );
    if let Some(hooks) = &integration.hooks {
        validate_agent_hooks(i, hooks, integration, check);
    }
    if let Some(trust) = &integration.trust {
        validate_agent_trust(i, trust, integration, check);
    }
    if let Some(extension) = &integration.extension {
        validate_agent_extension(i, extension, integration, check);
    }
    validate_agent_sandbox_mounts(i, integration, check);
    if let Some(store) = &integration.store {
        validate_agent_store(i, store, integration, check);
    }
    check(
        !integration.hooks_and_trust_overlap(),
        format!(
            "agent_integrations[{i}].trust.file and hooks.settings_rel_path must not be the same \
             path, or one below the other"
        ),
    );
    if let Some(launch) = &integration.launch {
        for (j, alias) in launch.aliases.iter().enumerate() {
            check(!alias.is_empty() && alias.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_') && alias != &integration.tool && !launch.aliases[..j].contains(alias), format!("agent_integrations[{i}].launch.aliases[{j}] must be a unique lowercase agent id"));
        }
        if let Some(flag) = &launch.oneshot_flag {
            let ends_with_dash = flag.starts_with('-');
            // Some CLIs spell one-shot mode as a subcommand, such as `opencode run`.
            let bare_subcommand = declaration_word_ok(flag) && !ends_with_dash;
            check(
                declaration_flag_ok(flag)
                    || (bare_subcommand && api_version >= 76),
                format!(
                    "agent_integrations[{i}].launch.oneshot_flag must be one shell-safe flag, or from api_version 76 a bare subcommand"
                ),
            );
        }
        for (field, flag) in [
            ("model_flag", &launch.model_flag),
            ("session_name_flag", &launch.session_name_flag),
        ] {
            if let Some(flag) = flag {
                check(
                    declaration_flag_ok(flag),
                    format!("agent_integrations[{i}].launch.{field} must be one shell-safe flag"),
                );
            }
        }
        if let Some(template) = &launch.instruction_flag {
            let valid = template.len() <= 256
                && template.starts_with('-')
                && template.matches("{}").count() == 1
                && template.split_once("{}").is_some_and(|(before, after)| {
                    (before.ends_with(' ') || before.ends_with('='))
                        && (after.is_empty() || after.starts_with(' '))
                })
                && template
                    .replacen("{}", "x", 1)
                    .split(' ')
                    .all(declaration_word_ok);
            check(valid, format!("agent_integrations[{i}].launch.instruction_flag must contain one whole shell-safe placeholder"));
        }
        fn yolo_valid(yolo: &AgentYoloDeclaration, nested: bool) -> bool {
            match yolo {
                AgentYoloDeclaration::Flag { flag } => declaration_flag_ok(flag),
                AgentYoloDeclaration::Always => true,
                AgentYoloDeclaration::Env { key, value } => {
                    declaration_env_name_ok(key) && declaration_value_ok(value)
                }
                AgentYoloDeclaration::EitherGeneration {
                    legacy_help_flag,
                    legacy,
                    current,
                } => {
                    !nested
                        && !matches!(**legacy, AgentYoloDeclaration::EitherGeneration { .. })
                        && !matches!(**current, AgentYoloDeclaration::EitherGeneration { .. })
                        && legacy_help_flag.as_deref().is_none_or(declaration_flag_ok)
                        && yolo_valid(legacy, true)
                        && yolo_valid(current, true)
                }
            }
        }
        if let Some(yolo) = &launch.yolo {
            check(
                yolo_valid(yolo, false),
                format!("agent_integrations[{i}].launch.yolo is invalid"),
            );
            check(
                api_version >= 76
                    || !matches!(yolo, AgentYoloDeclaration::EitherGeneration { .. }),
                format!(
                    "agent_integrations[{i}].launch.yolo either_generation requires api_version >= 76"
                ),
            );
        }
        for (key, value) in &launch.container_env {
            check(
                declaration_env_name_ok(key) && declaration_value_ok(value),
                format!("agent_integrations[{i}].launch.container_env[{key:?}] is invalid"),
            );
        }
        for (key, value) in &launch.env {
            let template_error = crate::agent_integration::validate_launch_template(value).err();
            check(
                declaration_env_name_ok(key)
                    && declaration_value_ok(value)
                    && template_error.is_none(),
                format!(
                    "agent_integrations[{i}].launch.env[{key:?}] must be an environment variable \
                     name that is not the host's own, and a template over {}{}",
                    crate::agent_integration::LAUNCH_ENV_VARIABLES.join(", "),
                    template_error
                        .map(|error| format!(": {error}"))
                        .unwrap_or_default(),
                ),
            );
        }
        // Ready and blocked markers are the same kind of value: on-screen text
        // compared case-insensitively against a capture. Both hold to one set
        // of rules.
        for (field, markers) in [
            ("ready_markers", &launch.ready_markers),
            ("blocked_markers", &launch.blocked_markers),
        ] {
            check(
                markers.len() <= 16,
                format!("agent_integrations[{i}].launch.{field} must declare at most 16 markers"),
            );
            for (j, marker) in markers.iter().enumerate() {
                check(
                    !marker.trim().is_empty()
                        && marker.chars().count() <= 128
                        && marker.chars().all(declaration_character_ok),
                    format!(
                        "agent_integrations[{i}].launch.{field}[{j}] must be a nonempty on-screen string of at most 128 characters"
                    ),
                );
            }
        }
        if let Some(hint) = &launch.install_hint {
            check(
                !hint.trim().is_empty()
                    && hint.len() <= 512
                    && hint.chars().all(declaration_character_ok),
                format!("agent_integrations[{i}].launch.install_hint is invalid"),
            );
        }
        if let Some(resume) = &launch.resume {
            let valid = match resume {
                AgentResumeDeclaration::Flag { flag } => declaration_flag_ok(flag),
                AgentResumeDeclaration::FlagPair {
                    existing,
                    new_session,
                } => declaration_flag_ok(existing) && declaration_flag_ok(new_session),
                AgentResumeDeclaration::Subcommand { command } => {
                    !command.is_empty()
                        && command.len() <= 64
                        && !command.starts_with('-')
                        && command.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_'
                        })
                }
            };
            check(
                valid,
                format!("agent_integrations[{i}].launch.resume is invalid"),
            );
            check(
                launch.capture.as_ref().is_some_and(|capture| {
                    capture.backend.captures_pane()
                        && (capture.host == AgentCaptureContext::PaneScoped
                            || capture.sandbox == AgentCaptureContext::PaneScoped)
                }),
                format!("agent_integrations[{i}].launch.resume requires pane-scoped capture"),
            );
        }
        if let Some(capture) = &launch.capture {
            check(
                launch.resume.is_some(),
                format!("agent_integrations[{i}].launch.capture requires resume"),
            );
            check(
                capture.backend.captures_pane()
                    && matches!(
                        capture.host,
                        AgentCaptureContext::PaneScoped | AgentCaptureContext::Unsupported
                    )
                    && matches!(
                        capture.sandbox,
                        AgentCaptureContext::PaneScoped | AgentCaptureContext::Unsupported
                    ),
                format!("agent_integrations[{i}].launch.capture combination is not supported"),
            );
            if capture.preassign {
                check(
                    matches!(
                        &launch.resume,
                        Some(AgentResumeDeclaration::FlagPair { .. })
                    ),
                    format!(
                        "agent_integrations[{i}].launch.capture.preassign requires resume kind = \"flag_pair\""
                    ),
                );
                check(
                    capture.backend == crate::agent_integration::AgentCaptureBackend::ExtensionSidecar,
                    format!(
                        "agent_integrations[{i}].launch.capture.preassign requires backend = \"extension_sidecar\"; omp resume needs a transcript path a minted id lacks"
                    ),
                );
            }
        }
    }
    if integration.detection.is_some() {
        check(
            status_integration,
            format!("agent_integrations[{i}].detection requires session.integration"),
        );
    }
    if let Some(reply) = &integration.reply_fallback {
        check(!integration.replies && !reply.allow.is_empty() && !reply.deny.is_empty() && reply.allow_always.as_ref().is_none_or(|keys| !keys.is_empty()), format!("agent_integrations[{i}].reply_fallback requires nonempty keys and native replies disabled"));
        for key in reply
            .allow
            .iter()
            .chain(&reply.deny)
            .chain(reply.allow_always.iter().flatten())
        {
            let valid = match key {
                AgentKeyDeclaration::Literal { value } => {
                    !value.is_empty()
                        && value.len() <= 32
                        && value.chars().all(declaration_character_ok)
                }
                AgentKeyDeclaration::Named { value } => matches!(
                    value.as_str(),
                    "Enter"
                        | "Tab"
                        | "Escape"
                        | "Space"
                        | "Backspace"
                        | "Up"
                        | "Down"
                        | "Left"
                        | "Right"
                        | "Home"
                        | "End"
                        | "PageUp"
                        | "PageDown"
                        | "F1"
                        | "F2"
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
            };
            check(
                valid,
                format!("agent_integrations[{i}].reply_fallback contains an invalid key"),
            );
        }
    }
}

/// Pane rules one declaration may carry. A rule set that needs more than this
/// is describing an agent whose pane wants a built-in detector.
const AGENT_PANE_RULES_MAX: usize = 32;
const AGENT_PANE_RULE_TEXT_MAX: usize = 256;
/// Bounds on one declaration. Each fits every built-in detector.
const AGENT_PANE_CLAUSE_DEPTH_MAX: usize = 3;
const AGENT_PANE_CLAUSES_MAX: usize = 64;
const AGENT_PANE_PATTERNS_MAX: usize = 128;
const AGENT_PANE_MARKERS_MAX: usize = 16;
const AGENT_PANE_MARKER_WRAP_MAX: usize = 8;

/// Rule ids core compares, which a plugin's rule must not pass for.
const AGENT_PANE_RESERVED_IDS: [&str; 9] = [
    "hook",
    "ready_prompt",
    "live_prompt_box",
    "no_rule",
    "owned_hook",
    "configured_status_rule",
    "configured_no_match",
    "capture_failed",
    "pane_unreadable",
];

/// Whether a detection table writes a key or a list that a host below API 76 cannot parse. The
/// parsed manifest cannot tell one set to its default from an absent one.
fn writes_pane_matcher_keys(doc: &toml::Value) -> bool {
    let tables = |list: Option<&toml::Value>| {
        let list = list.and_then(toml::Value::as_array);
        list.cloned().unwrap_or_default()
    };
    tables(doc.get("agent_integrations"))
        .iter()
        .filter_map(|integration| integration.get("detection"))
        .any(|detection| {
            detection.get("input_box").is_some()
                || detection.get("markers").is_some()
                || tables(detection.get("pane"))
                    .iter()
                    .filter_map(toml::Value::as_table)
                    .flatten()
                    .any(|(key, value)| {
                        !matches!(key.as_str(), "status" | "contains" | "regex") || !value.is_str()
                    })
        })
}

fn validate_agent_pane_rules(
    i: usize,
    detection: &crate::agent_integration::AgentDetectionDeclaration,
    has_command: bool,
    api_version: u32,
    check: &mut impl FnMut(bool, String),
) {
    let at = format!("agent_integrations[{i}].detection");
    let pane = detection.pane.as_deref().unwrap_or_default();
    let cuts_regions = detection.input_box.is_some() || !detection.markers.is_empty();
    check(
        detection.mode.reads_pane() || (pane.is_empty() && !cuts_regions),
        format!("{at}.pane requires mode = \"native_or_pane\""),
    );
    check(
        !detection.mode.reads_pane() || !pane.is_empty(),
        format!("{at}.mode = \"native_or_pane\" needs at least one pane rule"),
    );
    // Rules only ever read a program the host launches, so a declaration without
    // one would install nothing while still claiming the session's status.
    check(
        !detection.mode.reads_pane() || has_command,
        format!("{at}.pane requires command"),
    );
    check(
        pane.len() <= AGENT_PANE_RULES_MAX,
        format!("{at}.pane must hold at most {AGENT_PANE_RULES_MAX} rules"),
    );
    check(
        api_version >= PANE_MATCHER_API_VERSION || !cuts_regions,
        format!("{at}.input_box and markers require api_version >= {PANE_MATCHER_API_VERSION}"),
    );

    // Rules in the pre-76 form keep the regex crate's own default.
    const REGEX_SIZE: usize = 1 << 20;
    const LEGACY_REGEX_SIZE: usize = 10 << 20;

    #[derive(Clone, Copy)]
    enum PaneRegex {
        Plain(usize),
        BoxPrompt,
        StatusSuffix,
        StatusFooter,
    }

    // (where, pattern, compilation form if it is a regex)
    let mut patterns: Vec<(String, &str, Option<PaneRegex>)> = Vec::new();
    let mut clauses = 0;
    let mut ids = std::collections::HashSet::new();
    for (j, rule) in pane.iter().enumerate() {
        let at = format!("{at}.pane[{j}]");
        check(
            api_version >= PANE_MATCHER_API_VERSION || rule.single_pattern().is_some(),
            format!("{at} must set exactly one of contains or regex, as one string; anything else requires api_version >= {PANE_MATCHER_API_VERSION}"),
        );
        check(
            rule.status.is_some() != rule.keep_status,
            format!("{at} must set exactly one of status or keep_status"),
        );
        // The whole capture holds scrollback, which is not live chrome.
        check(
            !rule.visible || rule.region.is_some(),
            format!("{at}.visible needs a region"),
        );
        check(
            rule.id.as_deref().is_none_or(|id| {
                pane_name_ok(id) && !AGENT_PANE_RESERVED_IDS.contains(&id)
            }),
            format!("{at}.id must be lowercase letters, digits and underscores, and not an id the host uses"),
        );
        // The host names an unnamed rule `declared_<index>`.
        check(
            rule.id
                .as_deref()
                .is_none_or(|id| !id.starts_with("declared_") && ids.insert(id)),
            format!("{at}.id must be unique and must not start with declared_"),
        );
        check(
            rule.hook
                .as_ref()
                .and_then(|hook| hook.max_age_secs)
                .is_none_or(|secs| (1..=86400).contains(&secs)),
            format!("{at}.hook.max_age_secs must be 1..=86400"),
        );
        let mut nodes = Vec::new();
        collect_pane_clauses(at, 0, rule, &mut nodes);
        clauses += nodes.len() - 1;
        let regex_size = if rule.single_pattern().is_some() {
            LEGACY_REGEX_SIZE
        } else {
            REGEX_SIZE
        };
        for (at, depth, node) in nodes {
            check(
                depth <= AGENT_PANE_CLAUSE_DEPTH_MAX,
                format!("{at} is nested deeper than {AGENT_PANE_CLAUSE_DEPTH_MAX} clauses"),
            );
            check(
                depth == 0
                    || (node.id.is_none()
                        && node.status.is_none()
                        && !node.keep_status
                        && !node.visible
                        && node.hook.is_none()),
                format!("{at} is a clause, which takes only region and matcher keys"),
            );
            check(
                node.has_matcher() || node.is_hook_only(),
                format!("{at} must set contains or regex, another matcher, or only a hook"),
            );
            check(
                node.region
                    .as_deref()
                    .is_none_or(|region| pane_region_ok(region, detection)),
                format!(
                    "{at}.region is unknown, or names an input box or marker that is not declared"
                ),
            );
            check(
                node.min_lines
                    .is_none_or(|n| n > 0 && !node.line_regex.is_empty()),
                format!("{at}.min_lines must be at least 1 and needs line_regex"),
            );
            for (key, list, form) in [
                ("contains", &node.contains, None),
                ("contains_any", &node.contains_any, None),
                ("regex", &node.regex, Some(PaneRegex::Plain(regex_size))),
                (
                    "line_regex",
                    &node.line_regex,
                    Some(PaneRegex::Plain(regex_size)),
                ),
            ] {
                for pattern in list.as_slice() {
                    patterns.push((format!("{at}.{key}"), pattern, form));
                }
            }
        }
    }
    if let Some(input_box) = &detection.input_box {
        for (key, pattern, form) in [
            (
                "prompt",
                Some(input_box.prompt.as_str()),
                PaneRegex::BoxPrompt,
            ),
            (
                "status_suffix",
                input_box.status_suffix.as_deref(),
                PaneRegex::StatusSuffix,
            ),
            (
                "status_footer",
                input_box.status_footer.as_deref(),
                PaneRegex::StatusFooter,
            ),
        ] {
            if let Some(pattern) = pattern {
                patterns.push((format!("{at}.input_box.{key}"), pattern, Some(form)));
            }
        }
        for chrome in &input_box.chrome {
            patterns.push((
                format!("{at}.input_box.chrome"),
                chrome,
                Some(PaneRegex::Plain(REGEX_SIZE)),
            ));
        }
    }
    check(
        detection.markers.len() <= AGENT_PANE_MARKERS_MAX,
        format!("{at}.markers must hold at most {AGENT_PANE_MARKERS_MAX} markers"),
    );
    for (name, marker) in &detection.markers {
        let at = format!("{at}.markers.{name:?}");
        check(
            pane_name_ok(name),
            format!("{at} must be named in lowercase letters, digits and underscores"),
        );
        check(
            !marker.contains.is_empty() || !marker.line_regex.is_empty(),
            format!("{at} must set contains or line_regex"),
        );
        check(
            marker
                .wrap
                .is_none_or(|wrap| (1..=AGENT_PANE_MARKER_WRAP_MAX).contains(&wrap)),
            format!("{at}.wrap must be 1..={AGENT_PANE_MARKER_WRAP_MAX}"),
        );
        for pattern in marker.contains.as_slice() {
            patterns.push((format!("{at}.contains"), pattern, None));
        }
        for pattern in marker.line_regex.as_slice() {
            patterns.push((
                format!("{at}.line_regex"),
                pattern,
                Some(PaneRegex::Plain(REGEX_SIZE)),
            ));
        }
    }
    check(
        clauses <= AGENT_PANE_CLAUSES_MAX,
        format!("{at} must hold at most {AGENT_PANE_CLAUSES_MAX} any, all and not clauses"),
    );
    check(
        patterns.len() <= AGENT_PANE_PATTERNS_MAX,
        format!("{at} must hold at most {AGENT_PANE_PATTERNS_MAX} patterns"),
    );
    // Over a count limit the manifest is refused already, so compile nothing.
    if pane.len() > AGENT_PANE_RULES_MAX
        || detection.markers.len() > AGENT_PANE_MARKERS_MAX
        || clauses > AGENT_PANE_CLAUSES_MAX
        || patterns.len() > AGENT_PANE_PATTERNS_MAX
    {
        return;
    }
    for (at, pattern, form) in patterns {
        let text_ok = !pattern.trim().is_empty() && pattern.chars().all(declaration_character_ok);
        if let Some(form) = form {
            let (size, constraint) = match form {
                PaneRegex::Plain(size) => (size, ""),
                PaneRegex::BoxPrompt => (REGEX_SIZE, " that cannot match an empty line"),
                PaneRegex::StatusSuffix => (REGEX_SIZE, " that cannot match a zero-width suffix"),
                PaneRegex::StatusFooter => (REGEX_SIZE, ""),
            };
            check(
                text_ok && pattern.len() <= AGENT_PANE_RULE_TEXT_MAX && {
                    // Validate the wrapped pattern the host will actually compile.
                    let anchored = match form {
                        PaneRegex::Plain(_) => None,
                        PaneRegex::BoxPrompt => Some(format!("^(?:{pattern})")),
                        PaneRegex::StatusSuffix => Some(format!("(?:{pattern})$")),
                        PaneRegex::StatusFooter => Some(format!(r"\A(?:{pattern})\z")),
                    };
                    let compile = |pattern: &str| regex::RegexBuilder::new(pattern).size_limit(size).build();
                    let compiled = anchored.as_deref().unwrap_or(pattern);
                    (!matches!(form, PaneRegex::BoxPrompt) || compiled.len() <= AGENT_PANE_RULE_TEXT_MAX)
                        // Require valid standalone syntax too: an unbalanced pattern could
                        // take over the wrapper's parentheses and escape an anchor.
                        && (anchored.is_none() || compile(pattern).is_ok())
                        && compile(compiled).is_ok_and(|regex| match form {
                                PaneRegex::BoxPrompt => !regex.is_match(""),
                                // Same end-of-input contexts as the host's compiler: an empty
                                // input or the preceding character's word/newline class.
                                PaneRegex::StatusSuffix => !["", "a", "é", "!", "\n", "\r"]
                                    .into_iter()
                                    .any(|sample| regex.find_at(sample, sample.len()).is_some()),
                                _ => true,
                            })
                },
                format!(
                    "{at} must be a regex{constraint} of at most {AGENT_PANE_RULE_TEXT_MAX} bytes that compiles within {} MiB",
                    size >> 20
                ),
            );
        } else {
            check(
                text_ok && pattern.chars().count() <= AGENT_PANE_RULE_TEXT_MAX,
                format!(
                    "{at} must be a nonempty on-screen string of at most {AGENT_PANE_RULE_TEXT_MAX} characters"
                ),
            );
        }
    }
}

/// `rule` and every clause under it, each with its path and depth.
fn collect_pane_clauses<'a>(
    at: String,
    depth: usize,
    rule: &'a crate::agent_integration::AgentPaneRuleDeclaration,
    out: &mut Vec<(
        String,
        usize,
        &'a crate::agent_integration::AgentPaneRuleDeclaration,
    )>,
) {
    for (key, clauses) in [("any", &rule.any), ("all", &rule.all), ("not", &rule.not)] {
        for (k, clause) in clauses.iter().enumerate() {
            collect_pane_clauses(format!("{at}.{key}[{k}]"), depth + 1, clause, out);
        }
    }
    out.push((at, depth, rule));
}

fn pane_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Whether the host's pane detector can cut `region` for this declaration.
fn pane_region_ok(
    region: &str,
    detection: &crate::agent_integration::AgentDetectionDeclaration,
) -> bool {
    let args = |name: &str| {
        region
            .strip_prefix(name)?
            .strip_prefix('(')?
            .strip_suffix(')')
    };
    let lines_ok = |n: &str| n.trim().parse::<usize>().is_ok_and(|n| n > 0);
    let marker_ok = |name: &str| detection.markers.contains_key(name.trim());
    let marker_lines_ok = |(name, n): (&str, &str)| marker_ok(name) && lines_ok(n);
    match region {
        "whole_recent" | "collapsed_recent" | "unstacked_recent" | "osc_title" => true,
        "last_non_empty_above_prompt_box" | "prompt_box_body" => detection.input_box.is_some(),
        _ => {
            args("bottom_non_empty_lines").is_some_and(lines_ok)
                || args("after").is_some_and(|rest| {
                    rest.split_once(',')
                        .map_or_else(|| marker_ok(rest), marker_lines_ok)
                })
                || args("above")
                    .and_then(|rest| rest.split_once(','))
                    .is_some_and(marker_lines_ok)
        }
    }
}

impl PluginManifest {
    /// Parse and validate an `aoe-plugin.toml` document.
    pub fn from_toml_str(input: &str) -> Result<Self, ManifestError> {
        // Check api_version first so a newer manifest reports "upgrade aoe", not "unknown field".
        let doc = toml::from_str::<toml::Value>(input).ok();
        if let Some(found) = doc
            .as_ref()
            .and_then(|doc| doc.get("api_version").and_then(toml::Value::as_integer))
        {
            if found > API_VERSION as i64 {
                return Err(ManifestError::UnsupportedApiVersion {
                    found: found as u64,
                    max: API_VERSION,
                });
            }
        }
        let manifest: Self = toml::from_str(input)?;
        manifest.validate()?;
        if manifest.api_version < PANE_MATCHER_API_VERSION
            && doc.as_ref().is_some_and(writes_pane_matcher_keys)
        {
            return Err(ManifestError::Invalid(vec![format!(
                "agent_integrations.detection uses a key that requires api_version >= {PANE_MATCHER_API_VERSION}, even at its default value"
            )]));
        }
        Ok(manifest)
    }

    pub fn hash_bytes(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut out = String::with_capacity(7 + digest.len() * 2);
        out.push_str("sha256:");
        for byte in digest {
            write!(out, "{byte:02x}").expect("writing hex to a String cannot fail");
        }
        out
    }

    /// Check the host semver version against `aoe_version`, if declared.
    pub fn host_compat(&self, host: &str) -> Result<(), String> {
        let Some(req) = &self.aoe_version else {
            return Ok(());
        };
        let req = semver::VersionReq::parse(req)
            .map_err(|e| format!("aoe_version {req:?} is not a valid semver requirement: {e}"))?;
        let mut host_version = semver::Version::parse(host)
            .map_err(|e| format!("host aoe version {host:?} is not valid semver: {e}"))?;
        // Nightly `X.Y.(Z+1)-nightly.*` is built on stable `X.Y.Z`: match as that release, since
        // a plain requirement such as `>=1.20` never matches a prerelease.
        if host_version.pre.as_str().starts_with("nightly.") && host_version.patch > 0 {
            host_version.pre = semver::Prerelease::EMPTY;
            host_version.patch -= 1;
        }
        if req.matches(&host_version) {
            Ok(())
        } else {
            Err(format!("plugin requires aoe {req}; this host is {host}"))
        }
    }

    /// The declared `entry` of page `id`, if the manifest has one.
    pub fn page_entry(&self, id: &str) -> Option<&str> {
        self.ui
            .iter()
            .find(|u| u.slot == UiSlot::Page && u.id == id)
            .and_then(|u| u.entry.as_deref())
    }

    /// The declared `files` folder of page `id`, if it has one.
    pub fn page_files(&self, id: &str) -> Option<&str> {
        self.ui
            .iter()
            .find(|u| u.slot == UiSlot::Page && u.id == id)
            .and_then(|u| u.files.as_deref())
    }

    /// Whether page `id` asks for `https:` images.
    pub fn page_web_images(&self, id: &str) -> bool {
        self.ui
            .iter()
            .any(|u| u.slot == UiSlot::Page && u.id == id && u.web_images)
    }

    /// The `files` folders of all pages.
    pub fn page_folders(&self) -> impl Iterator<Item = &str> {
        self.ui
            .iter()
            .filter(|u| u.slot == UiSlot::Page)
            .filter_map(|u| u.files.as_deref())
    }

    /// The command of page `id`'s terminal view, program first.
    pub fn page_terminal(&self, id: &str) -> Option<&[String]> {
        self.ui
            .iter()
            .find(|u| u.slot == UiSlot::Page && u.id == id && !u.terminal.is_empty())
            .map(|u| u.terminal.as_slice())
    }

    /// Whether page `id` opted in to receive deep-link values.
    pub fn page_deep_link(&self, id: &str) -> bool {
        self.ui
            .iter()
            .any(|u| u.slot == UiSlot::Page && u.id == id && u.deep_link)
    }

    /// The provider call that answers a search for page `id`.
    pub fn page_search(&self, id: &str) -> Option<&ProviderCall> {
        let page = |u: &&UiContribution| u.slot == UiSlot::Page && u.id == id;
        let name = self.ui.iter().find(page)?.search.as_deref()?;
        self.provider_calls.iter().find(|call| call.name == name)
    }

    /// Whether pane `id` is lazy: the host asks the worker for its content when it is opened.
    pub fn pane_lazy(&self, id: &str) -> bool {
        self.ui
            .iter()
            .any(|u| u.slot == UiSlot::Pane && u.id == id && u.lazy)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        let mut errors = Vec::new();
        let mut check = |ok: bool, msg: String| {
            if !ok {
                errors.push(msg);
            }
        };

        check(
            (1..=API_VERSION).contains(&self.api_version),
            format!(
                "api_version {} is not supported (host supports 1..={API_VERSION})",
                self.api_version
            ),
        );
        check(!self.version.is_empty(), "version must not be empty".into());
        check(!self.name.is_empty(), "name must not be empty".into());
        let runtime_has_worker = self.runtime.is_none()
            || self
                .capabilities
                .iter()
                .any(|capability| capability.as_str() == "runtime.worker");
        check(
            runtime_has_worker,
            if runtime_has_worker {
                String::new()
            } else {
                "runtime requires the `runtime.worker` capability".into()
            },
        );

        if let Some(RuntimeSpec::Command {
            command,
            system,
            build,
        }) = &self.runtime
        {
            check(
                !command.is_empty(),
                "runtime command must not be empty".into(),
            );
            check(
                command.iter().all(|arg| !arg.is_empty()),
                "runtime command must not contain empty arguments".into(),
            );
            if let Some(program) = command.first().filter(|a| !a.is_empty()) {
                if *system {
                    check(
                        !looks_like_path(program),
                        format!(
                            "runtime command program {program:?} has `system = true` but is a path; \
                             a system dependency must be a bare program name resolved on PATH (like \"uv\" or \"python3\")"
                        ),
                    );
                } else {
                    check(
                        looks_like_path(program) && !std::path::Path::new(program).is_absolute(),
                        format!(
                            "runtime command program {program:?} must be a plugin-relative path \
                             (containing a separator, like \".venv/bin/worker\"); set `system = true` \
                             to depend on a program from the host PATH instead"
                        ),
                    );
                }
            }
            for (i, step) in build.iter().enumerate() {
                check(
                    !step.command.is_empty(),
                    format!("runtime.build[{i}].command must not be empty"),
                );
                check(
                    step.command.iter().all(|arg| !arg.is_empty()),
                    format!("runtime.build[{i}].command must not contain empty arguments"),
                );
                for p in &step.platforms {
                    check(
                        KNOWN_PLATFORMS.contains(&p.as_str()),
                        format!(
                            "runtime.build[{i}].platforms contains unknown platform {p:?}; expected one of linux, macos, windows"
                        ),
                    );
                }
            }
        }
        if let Some(RuntimeSpec::ReleaseBinary { asset, bin }) = &self.runtime {
            check(
                !asset.is_empty(),
                "runtime release-binary asset must not be empty".into(),
            );
            check(
                bin.as_ref().map(|b| !b.is_empty()).unwrap_or(true),
                "runtime release-binary bin must not be empty".into(),
            );
        }

        let mut group_ids = std::collections::HashSet::new();
        for (i, g) in self.command_groups.iter().enumerate() {
            check(
                cli_verb_ok(&g.id),
                format!(
                    "command_groups[{i}].id {:?} must be one bare lowercase CLI verb",
                    g.id
                ),
            );
            check(
                g.id != "help",
                format!("command_groups[{i}].id \"help\" is clap's own subcommand"),
            );
            check(
                group_ids.insert(g.id.as_str()),
                format!("command_groups must not repeat id {:?}", g.id),
            );
        }

        let has_browser_open = self
            .capabilities
            .iter()
            .any(|c| c.as_str() == "browser_open");
        let mut command_ids = std::collections::HashSet::new();
        for (i, c) in self.commands.iter().enumerate() {
            check(
                !c.id.is_empty(),
                format!("commands[{i}].id must not be empty"),
            );
            // The command id alone names the command for the palette, keybinds
            // and dispatch, so two groups cannot both publish `refresh`.
            check(
                command_ids.insert(c.id.as_str()),
                format!("commands must not repeat id {:?}", c.id),
            );
            if let Some(group) = &c.group {
                check(
                    self.api_version >= 27,
                    format!("commands[{i}].group requires api_version >= 27"),
                );
                check(
                    c.id != "help",
                    format!(
                        "commands[{i}].id \"help\" is the group's own help subcommand and cannot be a grouped command id"
                    ),
                );
                check(
                    cli_verb_ok(&c.id),
                    format!(
                        "commands[{i}].id {:?} must be one bare lowercase CLI verb when it names a group",
                        c.id
                    ),
                );
                check(
                    group_ids.contains(group.as_str()),
                    format!(
                        "commands[{i}].group {group:?} does not match any declared command_groups id"
                    ),
                );
            }
            if c.cli.is_some() {
                check(
                    !c.id.starts_with('-') && !c.id.contains('\0'),
                    format!(
                        "commands[{i}].id cannot start with '-' or contain NUL when cli is set"
                    ),
                );
                check(
                    self.api_version >= COMMAND_CLI_API_VERSION,
                    format!("commands[{i}].cli requires api_version >= {COMMAND_CLI_API_VERSION}"),
                );
                check(
                    c.action.is_none(),
                    format!("commands[{i}].cli cannot be used with a client action"),
                );
            }
            if let Some(ClientAction::OpenUiLink { slot, id }) = &c.action {
                check(
                    self.api_version >= 6,
                    format!("commands[{i}].action requires api_version >= 6"),
                );
                check(
                    has_browser_open,
                    format!("commands[{i}].action needs the `browser_open` capability"),
                );
                check(
                    slot.is_per_session(),
                    format!("commands[{i}].action open-ui-link slot must be per-session"),
                );
                check(
                    self.ui
                        .iter()
                        .filter(|u| u.slot == *slot && &u.id == id)
                        .count()
                        == 1,
                    format!(
                        "commands[{i}].action must reference exactly one ui slot ({}, {id})",
                        slot.as_str()
                    ),
                );
            }
        }
        for (i, k) in self.keybinds.iter().enumerate() {
            check(
                !k.command.is_empty(),
                format!("keybinds[{i}].command must not be empty"),
            );
            check(
                !k.key.is_empty(),
                format!("keybinds[{i}].key must not be empty"),
            );
        }
        let setting_keys: std::collections::HashSet<&str> =
            self.settings.iter().map(|s| s.key.as_str()).collect();
        let agent_setting_keys: std::collections::HashSet<&str> = self
            .settings
            .iter()
            .filter(|s| s.option_source == Some(OptionSource::AcpAgents))
            .map(|s| s.key.as_str())
            .collect();
        for (i, s) in self.settings.iter().enumerate() {
            check(
                !s.key.is_empty(),
                format!("settings[{i}].key must not be empty"),
            );
            check(
                s.value_type != SettingType::Select || !s.options.is_empty(),
                format!("settings[{i}] is a select but declares no options"),
            );
            check(
                match (s.min, s.max) {
                    (Some(lo), Some(hi)) => lo <= hi,
                    _ => true,
                },
                format!("settings[{i}].min must not exceed max"),
            );
            validate_object_list_settings(i, s, &setting_keys, &agent_setting_keys, &mut check);
            if let Some(def) = &s.default {
                let type_ok = match s.value_type {
                    SettingType::String
                    | SettingType::Select
                    | SettingType::DynamicSelect
                    | SettingType::Cron => def.is_str(),
                    SettingType::Bool => def.as_bool().is_some(),
                    SettingType::Integer => def.as_integer().is_some(),
                    SettingType::ObjectList => matches!(def, toml::Value::Array(_)),
                    SettingType::StringList => {
                        def.as_array().is_some_and(|a| a.iter().all(|e| e.is_str()))
                    }
                };
                check(
                    type_ok,
                    format!(
                        "settings[{i}].default does not match type {:?}",
                        s.value_type
                    ),
                );
                if s.value_type == SettingType::Select {
                    if let (Some(d), false) = (def.as_str(), s.options.is_empty()) {
                        check(
                            s.options.iter().any(|o| o == d),
                            format!("settings[{i}].default {d:?} is not one of the options"),
                        );
                    }
                }
                if s.value_type == SettingType::Integer {
                    if let Some(v) = def.as_integer() {
                        if let Some(lo) = s.min {
                            check(
                                v >= lo,
                                format!("settings[{i}].default {v} is below min {lo}"),
                            );
                        }
                        if let Some(hi) = s.max {
                            check(
                                v <= hi,
                                format!("settings[{i}].default {v} is above max {hi}"),
                            );
                        }
                    }
                }
                if s.value_type == SettingType::ObjectList {
                    if let toml::Value::Array(items) = def {
                        validate_object_list_default(i, s, items, &mut check);
                    }
                }
            }
        }
        for (i, t) in self.themes.iter().enumerate() {
            check(
                !t.name.is_empty(),
                format!("themes[{i}].name must not be empty"),
            );
            check(
                !t.path.is_empty(),
                format!("themes[{i}].path must not be empty"),
            );
        }
        for (i, s) in self.status.iter().enumerate() {
            check(
                !s.id.is_empty(),
                format!("status[{i}].id must not be empty"),
            );
        }
        let mut integration_tools = std::collections::HashSet::new();
        let status_integration = self
            .capabilities
            .iter()
            .any(|capability| capability.as_str() == "session.integration");
        let worker_runtime = self.runtime.is_some();
        for (i, integration) in self.agent_integrations.iter().enumerate() {
            validate_agent_declaration(
                i,
                integration,
                self.api_version,
                status_integration,
                worker_runtime,
                &mut check,
            );
            check(
                self.api_version >= 21
                    || (integration.launch.is_none()
                        && integration.detection.is_none()
                        && integration.reply_fallback.is_none()
                        && integration.session_id.is_none()
                        && integration.hooks.is_none()
                        && integration.trust.is_none()
                        && integration.extension.is_none()
                        && integration.sandbox_mounts.is_empty()
                        && integration.store.is_none()),
                format!("agent_integrations[{i}] declarations require api_version >= 21"),
            );
            check(
                self.api_version >= 22 || integration.session_id.is_none(),
                format!("agent_integrations[{i}].session_id requires api_version >= 22"),
            );
            if let Some(name) = &integration.display_name {
                check(
                    !name.is_empty()
                        && name.chars().count() <= crate::agent_integration::AGENT_DISPLAY_NAME_MAX
                        && name.trim() == name
                        && name.chars().all(declaration_character_ok),
                    format!(
                        "agent_integrations[{i}].display_name must be 1..={} printable characters without surrounding whitespace",
                        crate::agent_integration::AGENT_DISPLAY_NAME_MAX
                    ),
                );
            }
            if let Some(icon) = &integration.icon {
                check(
                    lucide_icon_name_ok(icon),
                    format!("agent_integrations[{i}].icon must be a lucide kebab-case icon name"),
                );
            }
            for (field, declared) in [
                ("display_name", integration.display_name.is_some()),
                ("icon", integration.icon.is_some()),
            ] {
                check(
                    self.api_version >= 33 || !declared,
                    format!("agent_integrations[{i}].{field} requires api_version >= 33"),
                );
            }
            check(
                self.api_version >= 34
                    || integration
                        .launch
                        .as_ref()
                        .and_then(|launch| launch.capture.as_ref())
                        .is_none_or(|capture| {
                            capture.backend
                                != crate::agent_integration::AgentCaptureBackend::ExtensionSidecar
                        }),
                format!(
                    "agent_integrations[{i}].launch.capture.backend = \"extension_sidecar\" requires api_version >= 34"
                ),
            );
            check(
                self.api_version >= 62
                    || !integration
                        .launch
                        .as_ref()
                        .and_then(|launch| launch.capture.as_ref())
                        .is_some_and(|capture| capture.preassign),
                format!(
                    "agent_integrations[{i}].launch.capture.preassign requires api_version >= 62"
                ),
            );
            if let Some(detection) = &integration.detection {
                validate_agent_pane_rules(
                    i,
                    detection,
                    integration.command.is_some(),
                    self.api_version,
                    &mut check,
                );
            }
            let pane_rules = integration
                .detection
                .as_ref()
                .is_some_and(|detection| detection.pane.is_some());
            check(
                self.api_version >= 39 || !pane_rules,
                format!("agent_integrations[{i}].detection.pane requires api_version >= 39"),
            );
            check(
                self.api_version >= 46 || integration.extension.is_none(),
                format!("agent_integrations[{i}].extension requires api_version >= 46"),
            );
            check(
                self.api_version >= 55 || integration.sandbox_mounts.is_empty(),
                format!("agent_integrations[{i}].sandbox_mounts requires api_version >= 55"),
            );
            check(
                self.api_version >= 68 || integration.store.is_none(),
                format!("agent_integrations[{i}].store requires api_version >= 68"),
            );
            check(
                self.api_version >= 75
                    || integration
                        .store
                        .as_ref()
                        .is_none_or(|store| store.transcript.is_none()),
                format!("agent_integrations[{i}].store.transcript requires api_version >= 75"),
            );
            if let Some(profile) = &integration.profile {
                check(
                    integration.command.is_some(),
                    format!("agent_integrations[{i}].profile requires command"),
                );
                check(
                    self.api_version >= 35,
                    format!("agent_integrations[{i}].profile requires api_version >= 35"),
                );
                check(
                    self.api_version >= 38 || profile.free_text_options.is_none(),
                    format!(
                        "agent_integrations[{i}].profile.free_text_options requires api_version >= 38"
                    ),
                );
                check(
                    self.api_version >= 74 || profile.tool_presentations.is_empty(),
                    format!(
                        "agent_integrations[{i}].profile.tool_presentations requires api_version >= 74"
                    ),
                );
                check(
                    integration.acp.is_some() || profile.tool_presentations.is_empty(),
                    format!("agent_integrations[{i}].profile.tool_presentations require acp"),
                );
                check(
                    self.api_version >= 49 || profile.mcp_title_separator.is_none(),
                    format!(
                        "agent_integrations[{i}].profile.mcp_title_separator requires api_version >= 49"
                    ),
                );
                check(
                    self.api_version >= 74
                        || (profile.use_agent_wording.is_none()
                            && profile.sign_in.is_none()
                            && profile.startup_error_hints.is_empty()),
                    format!(
                        "agent_integrations[{i}].profile.use_agent_wording, sign_in and \
                         startup_error_hints require api_version >= 74"
                    ),
                );
                check(
                    self.api_version >= 75 || profile.startup_banner.is_none(),
                    format!(
                        "agent_integrations[{i}].profile.startup_banner requires api_version >= 75"
                    ),
                );
                if profile.declares_execution() {
                    check(
                        self.api_version >= 57,
                        format!(
                            "agent_integrations[{i}].profile execution fields require api_version >= 57"
                        ),
                    );
                    check(
                        integration.acp.is_some(),
                        format!("agent_integrations[{i}].profile execution fields require acp"),
                    );
                }
                validate_agent_profile(i, profile, &mut check);
            }
            if let Some(acp) = &integration.acp {
                check(
                    self.api_version >= 37,
                    format!("agent_integrations[{i}].acp requires api_version >= 37"),
                );
                check(
                    self.api_version >= 42 || acp.adapter_args.is_empty(),
                    format!("agent_integrations[{i}].acp.adapter_args requires api_version >= 42"),
                );
                check(
                    self.capabilities
                        .iter()
                        .any(|capability| capability.as_str() == "acp.agent.provide"),
                    format!(
                        "agent_integrations[{i}].acp requires the acp.agent.provide capability"
                    ),
                );
                check(
                    self.api_version >= 75
                        || acp
                            .adapter
                            .as_ref()
                            .is_none_or(|adapter| adapter.agent_cli.is_none()),
                    format!(
                        "agent_integrations[{i}].acp.adapter.agent_cli requires api_version >= 75"
                    ),
                );
                check(
                    self.api_version >= 75 || acp.transcript_shared_with_cli.is_none(),
                    format!(
                        "agent_integrations[{i}].acp.transcript_shared_with_cli requires api_version >= 75"
                    ),
                );
                check(
                    self.api_version >= 60 || acp.profile.initial_mode.is_none(),
                    format!(
                        "agent_integrations[{i}].acp.profile.initial_mode requires api_version >= 60"
                    ),
                );
                check(
                    self.api_version >= 75 || acp.structured_fork.is_none(),
                    format!(
                        "agent_integrations[{i}].acp.structured_fork requires api_version >= 75"
                    ),
                );
                validate_acp_declaration(i, acp, &mut check);
            }
            for (table, declared) in [
                ("hooks", integration.hooks.is_some()),
                ("trust", integration.trust.is_some()),
            ] {
                check(
                    self.api_version >= 28 || !declared,
                    format!("agent_integrations[{i}].{table} requires api_version >= 28"),
                );
            }
            if let Some(hooks) = &integration.hooks {
                use crate::agent_integration::{AgentHookFormat, AgentHookIdentityField};
                let needs_58 = hooks.format == AgentHookFormat::JsonNamedGroups
                    || hooks.events.iter().any(|event| {
                        matches!(event.event.as_str(), "PreInvocation" | "PostInvocation")
                            || event.identity_field
                                == Some(AgentHookIdentityField::RootConversationId)
                    });
                check(
                    self.api_version >= 58 || !needs_58,
                    format!(
                        "agent_integrations[{i}].hooks: json_named_groups, PreInvocation, \
                         PostInvocation and root_conversation_id require api_version >= 58"
                    ),
                );
            }
            if let Some(trust) = &integration.trust {
                use crate::agent_integration::{
                    parse_trust_pointer, AgentTrustLocation, TrustPointer,
                };
                let needs_59 = trust.location == AgentTrustLocation::Home
                    || matches!(
                        parse_trust_pointer(&trust.pointer),
                        Some(TrustPointer::Append(_))
                    );
                check(
                    self.api_version >= 59 || !needs_59,
                    format!(
                        "agent_integrations[{i}].trust: location = \"home\" and a pointer ending \
                         in `/-` require api_version >= 59"
                    ),
                );
            }
            if let Some(delay) = integration
                .launch
                .as_ref()
                .and_then(|launch| launch.send_keys_enter_delay_ms)
            {
                check(
                    self.api_version >= 22,
                    format!(
                        "agent_integrations[{i}].launch.send_keys_enter_delay_ms requires api_version >= 22"
                    ),
                );
                check(
                    delay <= 2_000,
                    format!(
                        "agent_integrations[{i}].launch.send_keys_enter_delay_ms must be at most 2000"
                    ),
                );
            }
            // The worker reports forks, and from API 75 claude conversations, through
            // `session.capture.*`.
            let forks = integration
                .launch
                .as_ref()
                .is_some_and(|launch| launch.fork.is_some());
            check(
                integration.session_id.is_none()
                    || !(forks || (integration.tool == "claude" && self.api_version >= 75))
                    || self.capabilities.iter().any(|c| c.as_str() == "session.write"),
                format!(
                    "agent_integrations[{i}]: session_id with launch.fork, or for claude from api_version 75, requires the session.write capability"
                ),
            );
            if let Some(launch) = integration.launch.as_ref() {
                for (field, set) in [
                    ("session_name_flag", launch.session_name_flag.is_some()),
                    ("oneshot_cheap_model", launch.oneshot_cheap_model.is_some()),
                ] {
                    check(
                        !set || self.api_version >= 52,
                        format!(
                            "agent_integrations[{i}].launch.{field} requires api_version >= 52"
                        ),
                    );
                }
                if let Some(command) = &launch.resume_command {
                    check(
                        self.api_version >= 72,
                        format!(
                            "agent_integrations[{i}].launch.resume_command requires api_version >= 72"
                        ),
                    );
                    check(
                        resume_command_ok(command),
                        format!(
                            "agent_integrations[{i}].launch.resume_command must be a shell-safe command of at most 128 bytes with exactly one {{id}} placeholder"
                        ),
                    );
                }
                if let Some(fork) = &launch.fork {
                    check(
                        self.api_version >= 75,
                        format!("agent_integrations[{i}].launch.fork requires api_version >= 75"),
                    );
                    check(
                        launch.capture.is_some(),
                        format!("agent_integrations[{i}].launch.fork requires launch.capture"),
                    );
                    // A declared fork runs on the host only.
                    check(
                        launch.capture.as_ref().is_none_or(|capture| {
                            capture.host == crate::agent_integration::AgentCaptureContext::PaneScoped
                        }),
                        format!(
                            "agent_integrations[{i}].launch.fork requires launch.capture.host = \"pane_scoped\""
                        ),
                    );
                    // AoE chooses a `{child}` id, so it mints it as for a fresh launch.
                    check(
                        !fork.args.contains("{child}")
                            || launch.capture.as_ref().is_none_or(|capture| capture.preassign),
                        format!(
                            "agent_integrations[{i}].launch.fork.args with {{child}} requires launch.capture.preassign = true"
                        ),
                    );
                    // Only the capture worker can report a chosen child as never written.
                    // AoE reads a claude takeover's transcript itself.
                    check(
                        !fork.args.contains("{child}")
                            || integration.session_id.is_some()
                            || integration.tool == "claude",
                        format!(
                            "agent_integrations[{i}].launch.fork.args with {{child}} requires session_id"
                        ),
                    );
                    check(
                        fork_args_ok(&fork.args),
                        format!(
                            "agent_integrations[{i}].launch.fork.args must be at most 128 bytes of single-spaced options with exactly one {{parent}} and at most one {{child}}, each right after an option"
                        ),
                    );
                }
                if let Some(argv) = &launch.managed_argv {
                    check(
                        self.api_version >= 72,
                        format!(
                            "agent_integrations[{i}].launch.managed_argv requires api_version >= 72"
                        ),
                    );
                    for (field, list, ok) in [
                        (
                            "value_options",
                            &argv.value_options,
                            managed_option_ok as fn(&str) -> bool,
                        ),
                        ("switches", &argv.switches, managed_option_ok),
                        (
                            "forbidden_subcommands",
                            &argv.forbidden_subcommands,
                            managed_word_ok,
                        ),
                        ("selector_flags", &argv.selector_flags, managed_option_ok),
                        ("hook_disabling", &argv.hook_disabling, managed_option_ok),
                    ] {
                        check(
                            managed_list_ok(list.iter(), ok),
                            format!(
                                "agent_integrations[{i}].launch.managed_argv.{field} must hold at most 64 distinct entries of at most 64 bytes, each [A-Za-z0-9][-A-Za-z0-9_]* (options start with - or --)"
                            ),
                        );
                    }
                    let unless = &argv.hook_disabling_unless;
                    check(
                        managed_list_ok(unless.iter().map(|rule| &rule.option), managed_option_ok)
                            && unless.iter().all(|rule| managed_word_ok(&rule.contains)),
                        format!(
                            "agent_integrations[{i}].launch.managed_argv.hook_disabling_unless must hold at most 64 rules on distinct options, each contains one bare word"
                        ),
                    );
                    check(
                        !argv.switches.iter().any(|flag| argv.value_options.contains(flag)),
                        format!(
                            "agent_integrations[{i}].launch.managed_argv declares an option as both a switch and a value option"
                        ),
                    );
                    // A selector that validates as an argument would let a managed launch
                    // open a conversation AoE did not attest.
                    use crate::agent_integration::AgentResumeDeclaration;
                    let resume_flags = match &launch.resume {
                        Some(AgentResumeDeclaration::Flag { flag }) => vec![flag],
                        Some(AgentResumeDeclaration::FlagPair {
                            existing,
                            new_session,
                        }) => vec![existing, new_session],
                        _ => Vec::new(),
                    };
                    let fork_args = launch.fork.iter().flat_map(|fork| fork.args.split(' '));
                    check(
                        !argv
                            .selector_flags
                            .iter()
                            .chain(resume_flags)
                            .map(String::as_str)
                            .chain(fork_args)
                            .any(|flag| {
                                argv.switches
                                    .iter()
                                    .chain(&argv.value_options)
                                    .any(|option| option == flag)
                            }),
                        format!(
                            "agent_integrations[{i}].launch.managed_argv lists a selector, resume or fork flag as a switch or value option"
                        ),
                    );
                }
                if let Some(turns) = &launch.startup_turns {
                    check(
                        self.api_version >= 75,
                        format!(
                            "agent_integrations[{i}].launch.startup_turns requires api_version >= 75"
                        ),
                    );
                    for (field, list) in [
                        ("value_options", &turns.value_options),
                        ("optional_value_options", &turns.optional_value_options),
                        ("switches", &turns.switches),
                    ] {
                        check(
                            managed_list_ok(list.iter(), managed_option_ok),
                            format!(
                                "agent_integrations[{i}].launch.startup_turns.{field} must hold at most 64 distinct entries of at most 64 bytes, each [A-Za-z0-9][-A-Za-z0-9_]* (options start with - or --)"
                            ),
                        );
                    }
                    let lists = [
                        &turns.value_options,
                        &turns.optional_value_options,
                        &turns.switches,
                    ];
                    check(
                        (0..lists.len()).all(|left| {
                            (left + 1..lists.len()).all(|right| {
                                !lists[left].iter().any(|flag| lists[right].contains(flag))
                            })
                        }),
                        format!(
                            "agent_integrations[{i}].launch.startup_turns declares an option in more than one list"
                        ),
                    );
                }
                if let Some(model) = &launch.oneshot_cheap_model {
                    check(
                        declaration_word_ok(model) && model.len() <= 128 && !model.starts_with('-'),
                        format!(
                            "agent_integrations[{i}].launch.oneshot_cheap_model must be one shell-safe token of at most 128 bytes, not starting with '-'"
                        ),
                    );
                    check(
                        launch.model_flag.is_some() && launch.oneshot_flag.is_some(),
                        format!(
                            "agent_integrations[{i}].launch.oneshot_cheap_model requires model_flag and oneshot_flag"
                        ),
                    );
                }
                if launch.oneshot_flag_takes_prompt {
                    check(
                        self.api_version >= 48,
                        format!(
                            "agent_integrations[{i}].launch.oneshot_flag_takes_prompt requires api_version >= 48"
                        ),
                    );
                    check(
                        launch.oneshot_flag.is_some(),
                        format!(
                            "agent_integrations[{i}].launch.oneshot_flag_takes_prompt requires oneshot_flag"
                        ),
                    );
                }
                check(
                    launch.ready_markers.is_empty() || self.api_version >= 31,
                    format!(
                        "agent_integrations[{i}].launch.ready_markers requires api_version >= 31"
                    ),
                );
                check(
                    launch.blocked_markers.is_empty() || self.api_version >= 36,
                    format!(
                        "agent_integrations[{i}].launch.blocked_markers requires api_version >= 36"
                    ),
                );
            }
            if integration
                .launch
                .as_ref()
                .is_some_and(|launch| !launch.env.is_empty())
            {
                check(
                    self.api_version >= 54,
                    format!("agent_integrations[{i}].launch.env requires api_version >= 54"),
                );
            }
            check(
                if status_integration {
                    !integration.provider_versions.is_empty()
                        && integration.provider_versions.iter().all(|range| {
                            !range.trim().is_empty() && semver::VersionReq::parse(range).is_ok()
                        })
                } else {
                    integration.provider_versions.is_empty()
                },
                format!(
                    "agent_integrations[{i}].provider_versions must be empty for launch-only agents or valid semver requirements for status integrations"
                ),
            );
            check(
                !integration.tool.is_empty()
                    && integration.tool.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_'
                    }),
                format!("agent_integrations[{i}].tool must be a nonempty lowercase agent id"),
            );
            check(
                integration
                    .command
                    .as_ref()
                    .is_none_or(|command| !command.trim().is_empty()),
                format!("agent_integrations[{i}].command must not be blank"),
            );
            if let Some(command) = integration
                .command
                .as_deref()
                .filter(|command| !command.trim().is_empty())
            {
                check(
                    crate::agent_integration::launch_prefix(command).is_some(),
                    format!(
                        "agent_integrations[{i}].command {command:?} must start with literal \
                         NAME=value assignments and a literal executable that does not begin \
                         with `-`; quotes, backslashes, `$`, backticks, `~`, `#`, empty words, \
                         invalid assignment names, command separators, redirections, globs, \
                         braces and whitespace other than single spaces or tabs are not \
                         supported there (arguments after the executable are free-form)"
                    ),
                );
            }
            check(
                integration_tools.insert(integration.tool.as_str()),
                format!(
                    "agent_integrations must not repeat tool {:?}",
                    integration.tool
                ),
            );
        }
        if self
            .agent_integrations
            .iter()
            .any(|integration| integration.replies || !integration.provider_versions.is_empty())
        {
            check(
                status_integration,
                "provider status integrations require the session.integration capability".into(),
            );
        }
        check(
            self.screenshots.len() <= MAX_SCREENSHOTS,
            format!(
                "at most {MAX_SCREENSHOTS} screenshots are allowed (got {})",
                self.screenshots.len()
            ),
        );
        for (i, s) in self.screenshots.iter().enumerate() {
            check(
                screenshot_path_ok(&s.path),
                format!(
                    "screenshots[{i}].path {:?} must be a repository-relative image path \
                     (png/jpg/jpeg/gif/webp), not a URL or an absolute/traversing path",
                    s.path
                ),
            );
            check(
                !s.alt.trim().is_empty(),
                format!("screenshots[{i}].alt must not be empty"),
            );
        }
        if let Some(icon) = &self.icon {
            check(
                lucide_icon_name_ok(icon),
                format!("icon {icon:?} must be a lucide kebab-case icon name"),
            );
        }
        if let Some(path) = &self.icon_asset {
            check(
                screenshot_path_ok(path),
                format!(
                    "icon_asset {path:?} must be a repository-relative image path \
                     (png/jpg/jpeg/gif/webp), not a URL or an absolute/traversing path"
                ),
            );
        }
        if let Some(req) = &self.aoe_version {
            check(
                semver::VersionReq::parse(req).is_ok(),
                format!("aoe_version {req:?} is not a valid semver requirement"),
            );
        }
        // Newer fields force an api_version bump so older hosts say "upgrade aoe", not "unknown field".
        if self.api_version < 4 {
            check(
                self.status.is_empty(),
                "status contributions require api_version >= 4".into(),
            );
            check(
                self.aoe_version.is_none(),
                "aoe_version requires api_version >= 4".into(),
            );
        }
        if self.api_version < 5 {
            check(
                self.screenshots.is_empty(),
                "screenshots require api_version >= 5".into(),
            );
        }
        if self.api_version < 7 {
            check(self.icon.is_none(), "icon requires api_version >= 7".into());
            check(
                self.icon_asset.is_none(),
                "icon_asset requires api_version >= 7".into(),
            );
        }
        if self.api_version < 8 {
            check(
                self.ui.iter().all(|u| u.slot != UiSlot::ComposerAction),
                "composer-action UI slots require api_version >= 8".into(),
            );
        }
        if self.api_version < 25 {
            check(
                self.ui.iter().all(|u| u.slot != UiSlot::ComposerStatus),
                "composer-status UI slots require api_version >= 25".into(),
            );
        }
        if self.api_version < 27 {
            check(
                self.command_groups.is_empty(),
                "command_groups require api_version >= 27".into(),
            );
        }
        if self.api_version < 9 {
            check(
                self.settings.iter().all(|s| {
                    !matches!(
                        s.value_type,
                        SettingType::DynamicSelect | SettingType::ObjectList | SettingType::Cron
                    )
                }),
                "dynamic_select / object_list / cron settings require api_version >= 9".into(),
            );
        }
        if self.api_version < 11 {
            check(
                self.settings.iter().all(|s| {
                    s.fields
                        .iter()
                        .all(|f| f.value_type != ObjectFieldType::DynamicMultiSelect)
                }),
                "dynamic_multi_select settings fields require api_version >= 11".into(),
            );
        }
        if self.api_version < 13 {
            check(
                self.ui.iter().all(|u| u.slot != UiSlot::HomePane),
                "home-pane UI slots require api_version >= 13".into(),
            );
        }
        if self.api_version < 14 {
            check(
                self.settings.iter().all(|s| {
                    s.value_type != SettingType::StringList
                        && s.fields
                            .iter()
                            .all(|f| f.value_type != ObjectFieldType::StringList)
                }),
                "string_list settings require api_version >= 14".into(),
            );
        }
        if self.api_version < 15 {
            check(
                !self
                    .capabilities
                    .iter()
                    .any(|c| c.as_str() == "session.message"),
                "the session.message capability requires api_version >= 15".into(),
            );
        }
        if self.api_version < 16 {
            check(
                self.ui.iter().all(|u| u.slot != UiSlot::Page),
                "page UI slots require api_version >= 16".into(),
            );
        }
        if self.api_version < 17 {
            check(
                self.ui.iter().all(|u| u.slot != UiSlot::HeaderStart),
                "header-start UI slots require api_version >= 17".into(),
            );
        }
        if self.api_version < 18 {
            check(
                self.settings.iter().all(|s| !s.per_project),
                "per_project settings require api_version >= 18".into(),
            );
        }
        if self.api_version < 19 {
            check(
                self.agent_integrations.is_empty(),
                "agent_integrations require api_version >= 19".into(),
            );
            check(
                !self
                    .capabilities
                    .iter()
                    .any(|c| c.as_str() == "session.integration"),
                "the session.integration capability requires api_version >= 19".into(),
            );
        }
        if self.api_version < 32 {
            check(
                !self
                    .capabilities
                    .iter()
                    .any(|c| c.as_str() == "session.transcript.read"),
                "the session.transcript.read capability requires api_version >= 32".into(),
            );
        }
        if self.api_version < 47 {
            check(
                !self
                    .capabilities
                    .iter()
                    .any(|c| c.as_str() == "session.transcript.provide"),
                "the session.transcript.provide capability requires api_version >= 47".into(),
            );
        }
        if self.api_version < 20 {
            check(
                self.ui.iter().all(|u| !u.deep_link),
                "deep_link requires api_version >= 20".into(),
            );
        }
        if self.api_version < 43 {
            check(
                self.ui.iter().all(|u| !u.split_view),
                "split_view requires api_version >= 43".into(),
            );
        }
        if self.api_version < 50 {
            check(
                self.ui.iter().all(|u| u.visible_when.is_none()),
                "visible_when requires api_version >= 50".into(),
            );
        }
        if let Some(suggestions) = &self.suggestions {
            check(
                self.api_version >= 23,
                "suggestions require api_version >= 23".into(),
            );
            check(
                !suggestions.sources.is_empty(),
                "suggestions must declare at least one source".into(),
            );
            let mut criteria = std::collections::HashSet::new();
            for source in &suggestions.sources {
                let criterion = source.criterion.as_str();
                check(
                    !criterion.trim().is_empty()
                        && criterion.len() <= crate::suggestions::MAX_KEY_BYTES,
                    "suggestion source criterion must be non-empty and at most 256 bytes".into(),
                );
                check(
                    criteria.insert(criterion),
                    format!("duplicate suggestion source criterion {criterion:?}"),
                );
                check(
                    !source.label.trim().is_empty(),
                    format!("suggestion source {criterion:?} needs a label"),
                );
                check(
                    source
                        .variables
                        .iter()
                        .collect::<std::collections::HashSet<_>>()
                        .len()
                        == source.variables.len(),
                    format!("suggestion source {criterion:?} has duplicate variables"),
                );
                check(
                    source.variables.iter().all(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    }),
                    format!("suggestion source {criterion:?} variables must match [a-z0-9_]+"),
                );
            }
            check(
                self.runtime.is_some(),
                "suggestions require a runtime worker".into(),
            );
            check(
                self.capabilities
                    .iter()
                    .any(|cap| cap.as_str() == "runtime.worker"),
                "suggestions require the runtime.worker capability".into(),
            );
        }
        if let Some(hook) = self.hooks.as_ref().and_then(|h| h.mcp_rewrite.as_ref()) {
            check(
                self.api_version >= 24,
                "hooks.mcp_rewrite requires api_version >= 24".into(),
            );
            check(
                self.capabilities
                    .iter()
                    .any(|c| c.as_str() == "mcp.rewrite"),
                "hooks.mcp_rewrite requires the mcp.rewrite capability".into(),
            );
            check(
                self.runtime.is_some(),
                "hooks.mcp_rewrite requires a runtime worker".into(),
            );
            check(
                (1..=MCP_REWRITE_MAX_TIMEOUT_MS).contains(&hook.timeout_ms),
                format!("hooks.mcp_rewrite.timeout_ms must be 1..={MCP_REWRITE_MAX_TIMEOUT_MS}"),
            );
        }
        if !self.provider_calls.is_empty() {
            check(
                self.api_version >= 30,
                "provider_calls requires api_version >= 30".into(),
            );
            check(
                self.runtime.is_some(),
                "provider_calls requires a runtime worker".into(),
            );
            check(
                self.capabilities
                    .iter()
                    .any(|c| c.as_str() == "runtime.worker"),
                "provider_calls requires the runtime.worker capability".into(),
            );
            let mut seen = std::collections::HashSet::new();
            for call in &self.provider_calls {
                let name = &call.name;
                check(
                    !name.is_empty()
                        && name.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b)
                        }),
                    format!("provider_calls name {name:?} must match [a-z0-9_.-]+"),
                );
                check(
                    !matches!(name.as_str(), "." | ".."),
                    format!("provider_calls name {name:?} is a dot segment and cannot be routed"),
                );
                check(
                    !name.starts_with(PROVIDER_CALL_METHOD_PREFIX),
                    format!("provider_calls name {name:?} must not start with \"provider.\""),
                );
                check(
                    seen.insert(name.as_str()),
                    format!("duplicate provider_calls name {name:?}"),
                );
                check(
                    (1..=PROVIDER_CALL_MAX_TIMEOUT_MS).contains(&call.timeout_ms),
                    format!("provider_calls {name:?} timeout_ms must be 1..={PROVIDER_CALL_MAX_TIMEOUT_MS}"),
                );
                check(
                    (1..=PROVIDER_CALL_MAX_BYTES).contains(&call.max_bytes),
                    format!(
                        "provider_calls {name:?} max_bytes must be 1..={PROVIDER_CALL_MAX_BYTES}"
                    ),
                );
            }
        }
        if self
            .capabilities
            .iter()
            .any(|c| c.as_str() == MCP_SERVE_CAPABILITY)
        {
            check(
                self.api_version >= 26,
                "the mcp.serve capability requires api_version >= 26".into(),
            );
            check(
                self.runtime.is_some(),
                "the mcp.serve capability requires a runtime worker".into(),
            );
        }
        if self
            .capabilities
            .iter()
            .any(|c| c.as_str() == MCP_CONFIRM_CAPABILITY)
        {
            check(
                self.api_version >= 53,
                "the mcp.confirm capability requires api_version >= 53".into(),
            );
            check(
                self.capabilities
                    .iter()
                    .any(|c| c.as_str() == MCP_SERVE_CAPABILITY),
                "the mcp.confirm capability requires mcp.serve".into(),
            );
        }
        if self
            .capabilities
            .iter()
            .any(|c| c.as_str() == "speech.input")
        {
            check(
                self.api_version >= 74,
                "the speech.input capability requires api_version >= 74".into(),
            );
        }
        for cap in ["suggestions.read", "suggestions.write", "search.provide"] {
            if self.capabilities.iter().any(|c| c.as_str() == cap) {
                check(
                    self.api_version >= 75,
                    format!("the {cap} capability requires api_version >= 75"),
                );
            }
        }
        if self.api_version < 29 {
            check(
                self.ui.iter().all(|u| !u.lazy),
                "lazy requires api_version >= 29".into(),
            );
        }
        for key in self.setting_defaults.keys() {
            check(
                key.contains('.') && !key.starts_with('.') && !key.ends_with('.'),
                format!("setting_defaults key {key:?} must be a dotted core path like \"section.field\""),
            );
        }
        let mut page_ids = std::collections::HashSet::new();
        for (i, u) in self.ui.iter().enumerate() {
            check(!u.id.is_empty(), format!("ui[{i}].id must not be empty"));
            check(
                !u.lazy || u.slot == UiSlot::Pane,
                format!("ui[{i}]: lazy is only valid on a pane slot"),
            );
            if u.slot != UiSlot::Page {
                check(
                    u.title.is_none()
                        && u.icon.is_none()
                        && u.entry.is_none()
                        && u.files.is_none()
                        && !u.web_images
                        && !u.deep_link
                        && u.search.is_none()
                        && u.placement.is_none()
                        && !u.split_view
                        && u.visible_when.is_none()
                        && u.terminal.is_empty(),
                    format!(
                        "ui[{i}]: title, icon, entry, files, web_images, deep_link, search, placement, split_view, visible_when and terminal are only valid on a page slot"
                    ),
                );
                continue;
            }
            check(
                self.api_version >= 41 || u.placement != Some(PagePlacement::Sidebar),
                format!("ui[{i}].placement = \"sidebar\" requires api_version >= 41"),
            );
            if let Some(key) = &u.visible_when {
                check(
                    self.settings
                        .iter()
                        .filter(|s| &s.key == key)
                        .map(|s| s.value_type)
                        .eq([SettingType::Bool]),
                    format!("ui[{i}].visible_when {key:?} must name a bool setting this plugin declares once"),
                );
            }
            check(
                !u.web_images || self.api_version >= PAGE_WEB_IMAGES_API_VERSION,
                format!("ui[{i}].web_images requires api_version >= {PAGE_WEB_IMAGES_API_VERSION}"),
            );
            if let Some(call) = &u.search {
                check(
                    self.api_version >= PAGE_SEARCH_API_VERSION,
                    format!("ui[{i}].search requires api_version >= {PAGE_SEARCH_API_VERSION}"),
                );
                check(
                    self.capabilities
                        .iter()
                        .any(|c| c.as_str() == "search.provide"),
                    format!("ui[{i}].search requires the search.provide capability"),
                );
                check(
                    u.deep_link,
                    format!("ui[{i}].search requires deep_link = true, which opens its results"),
                );
                check(
                    self.provider_calls.iter().any(|c| &c.name == call),
                    format!(
                        "ui[{i}].search {call:?} must name one of this plugin's provider_calls"
                    ),
                );
            }
            if let Some(folder) = &u.files {
                check(
                    self.api_version >= PAGE_FILES_API_VERSION,
                    format!("ui[{i}].files requires api_version >= {PAGE_FILES_API_VERSION}"),
                );
                check(
                    in_tree_path_ok(folder) && !folder.split('/').any(|seg| seg == "."),
                    format!("ui[{i}].files must be a folder inside the plugin, not {folder:?}"),
                );
            }
            if let Some(program) = u.terminal.first() {
                check(
                    self.api_version >= PAGE_TERMINAL_API_VERSION,
                    format!("ui[{i}].terminal requires api_version >= {PAGE_TERMINAL_API_VERSION}"),
                );
                check(
                    self.capabilities
                        .iter()
                        .any(|c| c.as_str() == "process.spawn"),
                    format!("ui[{i}].terminal requires the process.spawn capability"),
                );
                check(
                    in_tree_path_ok(program),
                    format!("ui[{i}].terminal must start with a path inside the plugin, not {program:?}"),
                );
                // The approval shows the command, so nothing in it may be invisible there.
                check(
                    u.terminal.iter().all(|arg| {
                        arg.len() <= 512 && arg.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
                    }),
                    format!(
                        "ui[{i}].terminal must be printable ASCII, at most 512 characters each"
                    ),
                );
            }
            // The id is a URL path segment of the page route.
            check(
                u.id.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                format!(
                    "ui[{i}].id {:?} must use only letters, digits, - and _",
                    u.id
                ),
            );
            check(
                page_ids.insert(u.id.as_str()),
                format!("ui[{i}].id {:?} is declared by another page", u.id),
            );
            check(
                u.title.as_deref().is_some_and(|t| !t.trim().is_empty()),
                format!("ui[{i}] is a page and requires a title"),
            );
            if let Some(icon) = &u.icon {
                check(
                    lucide_icon_name_ok(icon),
                    format!("ui[{i}].icon {icon:?} must be a lucide kebab-case icon name"),
                );
            }
            check(
                u.entry.as_deref().is_some_and(page_entry_path_ok),
                format!(
                    "ui[{i}].entry {:?} must be a plugin-relative .html path, \
                     not a URL or an absolute/traversing path",
                    u.entry.as_deref().unwrap_or_default()
                ),
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ManifestError::Invalid(errors))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "id = \"a.b\"\nname = \"B\"\nversion = \"1.0.0\"\napi_version = ";

    #[test]
    fn suggestion_capabilities_need_api_75() {
        for cap in ["suggestions.read", "suggestions.write"] {
            let manifest = format!(
                "{HEAD}74\ncapabilities = [\"{cap}\"]\n[runtime]\nkind = \"command\"\nsystem = true\ncommand = [\"sleep\", \"1\"]\n"
            );
            let error = PluginManifest::from_toml_str(&manifest)
                .unwrap_err()
                .to_string();
            assert!(error.contains("requires api_version >= 75"), "{error}");
            let manifest = format!(
                "{HEAD}75\ncapabilities = [\"runtime.worker\", \"{cap}\"]\n[runtime]\nkind = \"command\"\nsystem = true\ncommand = [\"sleep\", \"1\"]\n"
            );
            PluginManifest::from_toml_str(&manifest).expect("API 75 accepts the capability");
        }
    }

    #[test]
    fn declared_pane_rules_need_api_39_and_one_matcher_each() {
        let manifest = |api_version: u32, mode: &str, rules: &str| {
            format!(
                "id = \"acme.panes\"\nname = \"Panes\"\nversion = \"1.0.0\"\napi_version = {api_version}\n\
                 capabilities = [\"session.integration\"]\n\
                 [[agent_integrations]]\ntool = \"helper\"\ncommand = \"helper\"\n\
                 provider_versions = [\">=1.0.0\"]\n\
                 [agent_integrations.detection]\nmode = \"{mode}\"\n{rules}"
            )
        };
        let running =
            "[[agent_integrations.detection.pane]]\nstatus = \"running\"\ncontains = \"Working\"\n";
        for version in [21, 30, 38] {
            let error =
                PluginManifest::from_toml_str(&manifest(version, "native_or_pane", running))
                    .unwrap_err()
                    .to_string();
            assert!(error.contains("requires api_version >= 39"), "{error}");
        }
        PluginManifest::from_toml_str(&manifest(39, "native_or_pane", running))
            .expect("a declared pane rule is valid on API 39");

        for (mode, rules, expected) in [
            (
                "native_only",
                running,
                "pane requires mode = \"native_or_pane\"",
            ),
            (
                "native_or_pane",
                "",
                "needs at least one pane rule",
            ),
            (
                "native_or_pane",
                "[[agent_integrations.detection.pane]]\nstatus = \"idle\"\ncontains = \"a\"\nregex = \"b\"\n",
                "must set exactly one of contains or regex",
            ),
            (
                "native_or_pane",
                "[[agent_integrations.detection.pane]]\nstatus = \"idle\"\n",
                "must set contains or regex",
            ),
            (
                "native_or_pane",
                "[[agent_integrations.detection.pane]]\nstatus = \"idle\"\nregex = \"(unclosed\"\n",
                "regex must be a regex",
            ),
            (
                "native_or_pane",
                "[[agent_integrations.detection.pane]]\nstatus = \"idle\"\nregex = \"a\\u202eb\"\n",
                "regex must be a regex",
            ),
            (
                "native_or_pane",
                "[[agent_integrations.detection.pane]]\nstatus = \"idle\"\nregex = \"a\\u001bb\"\n",
                "regex must be a regex",
            ),
        ] {
            let error = PluginManifest::from_toml_str(&manifest(39, mode, rules))
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{mode}: {error}");
        }
        PluginManifest::from_toml_str(&manifest(39, "native_only", ""))
            .expect("a declaration without pane rules keeps the API 21 shape");

        // The host's matcher language, on API 76. Each case is one rule's keys.
        let rule = |version, keys: &str| {
            let rules = format!("[[agent_integrations.detection.pane]]\n{keys}\n");
            PluginManifest::from_toml_str(&manifest(version, "native_or_pane", &rules))
                .map_err(|error| error.to_string())
        };
        let hook_only = "status = \"running\"\nhook = { status = \"running\", max_age_secs = 30 }";
        rule(76, hook_only).expect("a hook-only rule needs no matcher");
        rule(76, "status = \"idle\"\nregex = '\\w{100}'")
            .expect("the pre-76 form keeps the default size limit");
        let plain = "status = \"idle\"\ncontains = \"a\"";
        rule(75, plain).expect("the pre-76 form is valid below API 76");
        for keys in [
            hook_only.to_string(),
            format!("{plain}\nvisible = false"),
            format!("{plain}\nregex = []"),
            format!("{plain}\n[agent_integrations.detection.markers]"),
        ] {
            let error = rule(75, &keys).unwrap_err();
            assert!(
                error.contains("requires api_version >= 76"),
                "{keys}: {error}"
            );
        }
        for (keys, expected) in [
            ("contains = \"a\"", "exactly one of status or keep_status"),
            ("status = \"idle\"\nkeep_status = true\ncontains = \"a\"", "exactly one of status or keep_status"),
            ("status = \"waiting\"\ncontains = \"a\"\nvisible = true", "visible needs a region"),
            ("status = \"idle\"\ncontains = \"a\"\nid = \"ready_prompt\"", "id must be"),
            ("status = \"idle\"\ncontains = \"a\"\nid = \"hook\"", "id must be"),
            ("status = \"idle\"\ncontains = \"a\"\nid = \"x\"\n[[agent_integrations.detection.pane]]\nstatus = \"idle\"\ncontains = \"b\"\nid = \"x\"", "must be unique"),
            ("status = \"idle\"\ncontains = \"a\"\n[agent_integrations.detection.input_box]\nprompt = '(?x)> # c'", "input_box.prompt must be"),
            ("status = \"idle\"\ncontains = \"a\"\nextends = \"spinner\"", "unknown field"),
            ("status = \"idle\"\ncontains = \"a\"\nregion = \"hook\"", "region is unknown"),
            ("status = \"idle\"\ncontains = \"a\"\nregion = \"prompt_box_body\"", "not declared"),
            ("status = \"idle\"\ncontains = \"a\"\nregion = \"after(menu)\"", "not declared"),
            ("status = \"idle\"\nregion = \"whole_recent\"\nhook = { status = \"idle\" }", "another matcher"),
            ("status = \"idle\"\nnot = [{ contains = \"a\", status = \"idle\" }]", "is a clause"),
            (
                "status = \"idle\"\nall = [{ all = [{ all = [{ all = [{ contains = \"a\" }] }] }] }]",
                "nested deeper than 3",
            ),
            ("status = \"idle\"\nid = \"x\"\nregex = '\\w{100}'", "regex must be a regex"),
            ("status = \"idle\"\nhook = { status = \"idle\", max_age_secs = 86401 }", "must be 1..=86400"),
        ] {
            let error = rule(76, keys).unwrap_err();
            assert!(error.contains(expected), "{keys}: {error}");
        }
    }

    #[test]
    fn declared_pane_status_geometry_is_optional_bounded_and_gated_at_api_76() {
        let manifest = |version, keys: &str| {
            PluginManifest::from_toml_str(&format!(
                r#"{HEAD}{version}
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "helper"
command = "helper"
provider_versions = [">=1.0.0"]
[agent_integrations.detection]
mode = "native_or_pane"
[[agent_integrations.detection.pane]]
status = "running"
contains = "Working"
[agent_integrations.detection.input_box]
prompt = '^>'
{keys}
"#,
            ))
        };
        let geometry = r"status_suffix = '\[\d+messageshidden\]'
status_footer = 'mode\nlist'";
        let error = manifest(75, geometry).unwrap_err().to_string();
        assert!(
            error.contains("input_box and markers require api_version >= 76"),
            "{error}"
        );
        for (keys, suffix, footer) in [
            ("", None, None),
            (
                geometry,
                Some(r"\[\d+messageshidden\]"),
                Some(r"mode\nlist"),
            ),
        ] {
            let parsed = manifest(76, keys).unwrap();
            let encoded = serde_json::to_value(&parsed.agent_integrations[0]).unwrap();
            let input_box = &encoded["detection"]["input_box"];
            assert_eq!(
                input_box.get("status_suffix").map(|v| v.as_str().unwrap()),
                suffix
            );
            assert_eq!(
                input_box.get("status_footer").map(|v| v.as_str().unwrap()),
                footer
            );
        }
        for key in ["status_suffix", "status_footer"] {
            for pattern in [
                "''".to_owned(),
                "'('".to_owned(),
                "'a)|b(?:c'".to_owned(), // Valid only if it can consume the wrapper's parentheses.
                "'(?x)word # hides the wrapper'".to_owned(),
                r"'\w{100}'".to_owned(),
                r#""mode\nlist""#.to_owned(), // TOML decodes this to a literal LF.
                r#""a\u202eb""#.to_owned(),
                format!("'{}'", "é".repeat(129)),
            ] {
                let error = manifest(76, &format!("{key} = {pattern}"))
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains(&format!("input_box.{key} must be a regex")),
                    "{pattern}: {error}"
                );
            }
        }
        for suffix in ["(?:hidden)?", r"hidden|\b", r"(?-u:\B)\b"] {
            let error = manifest(76, &format!("status_suffix = '{suffix}'"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("cannot match a zero-width suffix"),
                "{error}"
            );
        }

        // The pane matcher, prompt, suffix and footer each use one pattern slot.
        let at_limit = format!(
            "{geometry}\nchrome = [{}]",
            "'hint', ".repeat(AGENT_PANE_PATTERNS_MAX - 4)
        );
        manifest(76, &at_limit).expect("geometry fits in the pattern budget");
        let over_limit = format!(
            "{geometry}\nchrome = [{}]",
            "'hint', ".repeat(AGENT_PANE_PATTERNS_MAX - 3)
        );
        let error = manifest(76, &over_limit).unwrap_err().to_string();
        assert!(error.contains("must hold at most 128 patterns"), "{error}");
    }

    fn object_list_toml(api_version: u32) -> String {
        format!(
            "id = \"acme.cron\"\nname = \"Cron\"\nversion = \"1.0.0\"\napi_version = {api_version}\n\n\
             [[settings]]\nkey = \"jobs\"\nlabel = \"Jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\nmin_items = 0\nmax_items = 50\n\n\
             [[settings.fields]]\nkey = \"agent_id\"\nlabel = \"Agent\"\ntype = \"dynamic_select\"\noption_source = \"acp.agents\"\nrequired = true\n\n\
             [[settings.fields]]\nkey = \"model_id\"\nlabel = \"Model\"\ntype = \"dynamic_select\"\noption_source = \"acp.models\"\ndepends_on = [\"agent_id\"]\n\n\
             [[settings.fields]]\nkey = \"schedule\"\nlabel = \"Schedule\"\ntype = \"cron\"\nrequired = true\n"
        )
    }

    fn multi_select_toml(api_version: u32) -> String {
        format!(
            "{HEAD}{api_version}\n\n\
             [[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\n\
             [[settings.fields]]\nkey = \"projects\"\ntype = \"dynamic_multi_select\"\noption_source = \"projects\"\n"
        )
    }

    fn open_ui_link_toml(api_version: u32, caps: &str, ui_slot: &str, action_slot: &str) -> String {
        format!(
            "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\napi_version = {api_version}\ncapabilities = [{caps}]\n\n\
             [[ui]]\nslot = \"{ui_slot}\"\nid = \"link\"\n\n\
             [[commands]]\nid = \"open\"\ntitle = \"Open\"\n[commands.action]\nkind = \"open-ui-link\"\nslot = \"{action_slot}\"\nid = \"link\"\n"
        )
    }

    fn home_pane_toml(api_version: u32) -> String {
        format!(
            "id = \"acme.diag\"\nname = \"Diag\"\nversion = \"1.0.0\"\napi_version = {api_version}\n\n\
             [[ui]]\nslot = \"home-pane\"\nid = \"mem\"\n"
        )
    }

    fn string_list_toml(api_version: u32) -> String {
        format!(
            "{HEAD}{api_version}\n\n\
             [[settings]]\nkey = \"tags\"\nlabel = \"Tags\"\ntype = \"string_list\"\n"
        )
    }

    fn string_list_field_toml(api_version: u32) -> String {
        format!(
            "{HEAD}{api_version}\n\n\
             [[settings]]\nkey = \"snooze\"\nlabel = \"Snooze rules\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\n\
             [[settings.fields]]\nkey = \"match\"\nlabel = \"URL patterns\"\ntype = \"string_list\"\nrequired = true\n\n\
             [[settings.fields]]\nkey = \"gate\"\nlabel = \"Gate check command\"\ntype = \"string\"\nrequired = true\n"
        )
    }

    fn mcp_rewrite_toml(api_version: u32, caps: &str, hook_body: &str) -> String {
        format!(
            "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = {api_version}\n\
             capabilities = [{caps}]\n\n\
             [runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n\n\
             [hooks.mcp_rewrite]\n{hook_body}"
        )
    }

    fn provider_calls_toml(api_version: u32, caps: &str, calls: &str) -> String {
        format!(
            "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = {api_version}\n\
             capabilities = [{caps}]\n\n\
             [runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n\n{calls}"
        )
    }

    #[test]
    fn provider_calls_are_validated() {
        let caps = "\"runtime.worker\"";
        let call = |body: &str| format!("[[provider_calls]]\n{body}");
        let no_runtime =
            "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = 30\n\
             capabilities = [\"runtime.worker\"]\n\n[[provider_calls]]\nname = \"a\"\n"
                .to_string();
        rejects(&[
            (
                "below v30",
                provider_calls_toml(29, caps, &call("name = \"a\"\n")),
                "api_version >= 30",
            ),
            (
                "missing capability",
                provider_calls_toml(30, "", &call("name = \"a\"\n")),
                "runtime.worker capability",
            ),
            ("missing runtime", no_runtime, "runtime worker"),
            (
                "empty name",
                provider_calls_toml(30, caps, &call("name = \"\"\n")),
                "[a-z0-9_.-]+",
            ),
            (
                "uppercase name",
                provider_calls_toml(30, caps, &call("name = \"Foo\"\n")),
                "[a-z0-9_.-]+",
            ),
            (
                "dot segment",
                provider_calls_toml(30, caps, &call("name = \".\"\n")),
                "dot segment",
            ),
            (
                "double dot segment",
                provider_calls_toml(30, caps, &call("name = \"..\"\n")),
                "dot segment",
            ),
            (
                "reserved prefix",
                provider_calls_toml(30, caps, &call("name = \"provider.x\"\n")),
                "must not start with",
            ),
            (
                "duplicate",
                provider_calls_toml(
                    30,
                    caps,
                    &format!("{}\n{}", call("name = \"a\"\n"), call("name = \"a\"\n")),
                ),
                "duplicate provider_calls",
            ),
            (
                "zero timeout",
                provider_calls_toml(30, caps, &call("name = \"a\"\ntimeout_ms = 0\n")),
                "timeout_ms",
            ),
            (
                "huge timeout",
                provider_calls_toml(30, caps, &call("name = \"a\"\ntimeout_ms = 60001\n")),
                "timeout_ms",
            ),
            (
                "zero max_bytes",
                provider_calls_toml(30, caps, &call("name = \"a\"\nmax_bytes = 0\n")),
                "max_bytes",
            ),
            (
                "huge max_bytes",
                provider_calls_toml(30, caps, &call("name = \"a\"\nmax_bytes = 16777217\n")),
                "max_bytes",
            ),
            (
                "unknown key",
                provider_calls_toml(30, caps, &call("name = \"a\"\nbogus = 1\n")),
                "bogus",
            ),
        ]);
    }

    #[test]
    fn mcp_rewrite_hook_is_validated() {
        let ok_caps = "\"runtime.worker\", \"mcp.rewrite\"";
        let no_runtime =
            "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = 24\n\
             capabilities = [\"mcp.rewrite\"]\n\n[hooks.mcp_rewrite]\n"
                .to_string();
        rejects(&[
            (
                "below v23",
                mcp_rewrite_toml(23, ok_caps, ""),
                "api_version >= 24",
            ),
            (
                "missing capability",
                mcp_rewrite_toml(24, "\"runtime.worker\"", ""),
                "mcp.rewrite capability",
            ),
            ("missing runtime", no_runtime, "runtime worker"),
            (
                "zero timeout",
                mcp_rewrite_toml(24, ok_caps, "timeout_ms = 0\n"),
                "timeout_ms",
            ),
            (
                "huge timeout",
                mcp_rewrite_toml(24, ok_caps, "timeout_ms = 30001\n"),
                "timeout_ms",
            ),
            (
                "bad scope",
                mcp_rewrite_toml(24, ok_caps, "applies_to = \"never\"\n"),
                "applies_to",
            ),
            (
                "unknown hook key",
                mcp_rewrite_toml(24, ok_caps, "bogus = 1\n"),
                "bogus",
            ),
        ]);
    }

    fn rejects(cases: &[(&str, String, &str)]) {
        for (label, toml, needle) in cases {
            let err = PluginManifest::from_toml_str(toml).unwrap_err().to_string();
            assert!(err.contains(needle), "{label}: {err}");
        }
    }

    #[test]
    fn v9_object_list_manifest_parses_and_validates() {
        let m = PluginManifest::from_toml_str(&object_list_toml(9)).expect("v9 manifest parses");
        let jobs = &m.settings[0];
        assert_eq!(jobs.value_type, SettingType::ObjectList);
        assert_eq!(jobs.item_id_key.as_deref(), Some("id"));
        assert_eq!(jobs.fields.len(), 3);
        assert_eq!(jobs.fields[0].value_type, ObjectFieldType::DynamicSelect);
        assert_eq!(jobs.fields[0].option_source, Some(OptionSource::AcpAgents));
        assert_eq!(jobs.fields[1].depends_on, vec!["agent_id".to_string()]);
        assert_eq!(jobs.fields[2].value_type, ObjectFieldType::Cron);
    }

    #[test]
    fn newer_setting_shapes_are_gated_on_their_api_version() {
        rejects(&[
            (
                "object_list below v9",
                object_list_toml(8),
                "api_version >= 9",
            ),
            (
                "dynamic_multi_select below v11",
                multi_select_toml(10),
                "api_version >= 11",
            ),
            (
                "string_list below v14",
                string_list_toml(13),
                "api_version >= 14",
            ),
            (
                "string_list field below v14",
                string_list_field_toml(13),
                "api_version >= 14",
            ),
        ]);
        let err = PluginManifest::from_toml_str(&home_pane_toml(12))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("home-pane") && err.contains("api_version"),
            "{err}"
        );
        PluginManifest::from_toml_str(&home_pane_toml(13)).expect("home-pane parses from v13");
    }

    #[test]
    fn mcp_serve_capability_is_validated() {
        let toml = |v: u32, runtime: bool| {
            let rt = if runtime {
                "\n[runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n"
            } else {
                ""
            };
            format!(
                "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = {v}\ncapabilities = [\"runtime.worker\", \"mcp.serve\"]\n{rt}"
            )
        };
        rejects(&[
            (
                "mcp.serve below v26",
                toml(25, true),
                "mcp.serve capability requires api_version >= 26",
            ),
            (
                "mcp.serve without runtime",
                toml(26, false),
                "mcp.serve capability requires a runtime worker",
            ),
        ]);
        PluginManifest::from_toml_str(&toml(26, true)).expect("v26 mcp.serve parses");
    }

    #[test]
    fn mcp_confirm_capability_is_validated() {
        let toml = |v: u32, caps: &str| {
            format!(
                "id = \"acme.gate\"\nname = \"Gate\"\nversion = \"1.0.0\"\napi_version = {v}\ncapabilities = [{caps}]\n[runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n"
            )
        };
        let all = "\"runtime.worker\", \"mcp.serve\", \"mcp.confirm\"";
        rejects(&[
            (
                "mcp.confirm below v53",
                toml(52, all),
                "mcp.confirm capability requires api_version >= 53",
            ),
            (
                "mcp.confirm without mcp.serve",
                toml(53, "\"runtime.worker\", \"mcp.confirm\""),
                "mcp.confirm capability requires mcp.serve",
            ),
        ]);
        PluginManifest::from_toml_str(&toml(53, all)).expect("v53 mcp.confirm parses");
    }

    #[test]
    fn session_transcript_read_capability_is_gated_on_v32() {
        let toml = |v: u32| {
            format!(
                "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\napi_version = {v}\ncapabilities = [\"runtime.worker\", \"session.transcript.read\"]\n"
            )
        };
        rejects(&[(
            "session.transcript.read below v32",
            toml(31),
            "api_version >= 32",
        )]);
        PluginManifest::from_toml_str(&toml(32)).expect("v32 parses");
    }

    #[test]
    fn page_slot_validates_its_fields_and_api_version() {
        let page = |v: u32, body: &str| format!("{HEAD}{v}\n\n[[ui]]\nslot = \"page\"\n{body}");
        let ok =
            "id = \"board\"\ntitle = \"Board\"\nicon = \"kanban\"\nentry = \"dist/board.html\"\n";
        let m = PluginManifest::from_toml_str(&page(16, ok)).expect("v16 page parses");
        assert_eq!(m.page_entry("board"), Some("dist/board.html"));
        assert_eq!(m.page_entry("other"), None);

        let with_entry = |entry: &str| {
            page(
                16,
                &format!("id = \"b\"\ntitle = \"B\"\nentry = \"{entry}\"\n"),
            )
        };
        rejects(&[
            (
                "page below v16",
                page(15, ok),
                "page UI slots require api_version >= 16",
            ),
            (
                "missing entry",
                page(16, "id = \"b\"\ntitle = \"B\"\n"),
                "plugin-relative .html",
            ),
            (
                "absolute entry",
                with_entry("/etc/x.html"),
                "plugin-relative .html",
            ),
            (
                "traversing entry",
                with_entry("../x.html"),
                "plugin-relative .html",
            ),
            (
                "non-html entry",
                with_entry("x.js"),
                "plugin-relative .html",
            ),
            (
                "url entry",
                with_entry("https://e.com/x.html"),
                "plugin-relative .html",
            ),
            (
                "missing title",
                page(16, "id = \"b\"\nentry = \"x.html\"\n"),
                "requires a title",
            ),
            (
                "bad icon",
                page(
                    16,
                    "id = \"b\"\ntitle = \"B\"\nicon = \"Bad Icon\"\nentry = \"x.html\"\n",
                ),
                "lucide",
            ),
            (
                "id not url-safe",
                page(16, "id = \"a/b\"\ntitle = \"B\"\nentry = \"x.html\"\n"),
                "letters, digits",
            ),
            (
                "duplicate page id",
                format!("{}\n[[ui]]\nslot = \"page\"\n{ok}", page(16, ok)),
                "declared by another page",
            ),
            (
                "page fields on another slot",
                format!("{HEAD}16\n\n[[ui]]\nslot = \"card\"\nid = \"c\"\nentry = \"x.html\"\n"),
                "only valid on a page slot",
            ),
        ]);
    }

    #[test]
    fn page_search_needs_its_permission_a_deep_link_and_a_declared_call() {
        let page = |version: u32, capabilities: &str, extra: &str| {
            format!(
                "{HEAD}{version}\ncapabilities = [\"runtime.worker\"{capabilities}]\n\n\
                 [runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n\
                 [[provider_calls]]\nname = \"notes.find\"\n\n\
                 [[ui]]\nslot = \"page\"\nid = \"b\"\ntitle = \"B\"\nentry = \"x.html\"\n{extra}"
            )
        };
        let grant = ", \"search.provide\"";
        let linked = "deep_link = true\nsearch = \"notes.find\"\n";
        let m = PluginManifest::from_toml_str(&page(75, grant, linked)).expect("parses");
        assert_eq!(m.page_search("b").unwrap().name, "notes.find");
        assert!(m.page_search("other").is_none());
        rejects(&[
            (
                "old version",
                page(74, "", linked),
                "requires api_version >= 75",
            ),
            (
                "no permission",
                page(75, "", linked),
                "search.provide capability",
            ),
            (
                "no deep link",
                page(75, grant, "search = \"notes.find\"\n"),
                "requires deep_link",
            ),
            (
                "unknown call",
                page(75, grant, "deep_link = true\nsearch = \"x\"\n"),
                "must name one of",
            ),
        ]);
    }

    #[test]
    fn page_deep_link_is_a_page_only_opt_in_and_values_are_checked() {
        let page = |extra: &str| {
            format!(
                "{HEAD}20\n\n[[ui]]\nslot = \"page\"\nid = \"b\"\ntitle = \"B\"\nentry = \"x.html\"\n{extra}"
            )
        };
        let m = PluginManifest::from_toml_str(&page("deep_link = true\n")).expect("parses");
        assert!(m.page_deep_link("b"));
        let m = PluginManifest::from_toml_str(&page("")).expect("parses");
        assert!(!m.page_deep_link("b"));
        assert!(!m.page_deep_link("other"));
        rejects(&[(
            "deep_link on another slot",
            format!("{HEAD}20\n\n[[ui]]\nslot = \"card\"\nid = \"c\"\ndeep_link = true\n"),
            "only valid on a page slot",
        )]);
        rejects(&[(
            "deep_link before api_version 20",
            format!(
                "{HEAD}19\n\n[[ui]]\nslot = \"page\"\nid = \"b\"\ntitle = \"B\"\nentry = \"x.html\"\ndeep_link = true\n"
            ),
            "deep_link requires api_version >= 20",
        )]);

        for ok in ["a", "abc-123_.~X", &"a".repeat(128)] {
            assert!(deep_link_value_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "a b",
            "a/b",
            "a?b",
            "a&b",
            "a%20b",
            "é",
            &"a".repeat(129),
        ] {
            assert!(!deep_link_value_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_page_terminal_is_a_visible_command_inside_the_plugin() {
        let ui = |api: u32, caps: &str, slot: &str, terminal: &str| {
            let page = if slot == "page" {
                "title = \"B\"\nentry = \"x.html\"\n"
            } else {
                ""
            };
            format!(
                "{HEAD}{api}\ncapabilities = [{caps}]\n\n[[ui]]\nslot = \"{slot}\"\nid = \"b\"\n{page}terminal = {terminal}\n"
            )
        };
        const SPAWN: &str = "\"process.spawn\"";
        const API: u32 = PAGE_TERMINAL_API_VERSION;
        let m = PluginManifest::from_toml_str(&ui(API, SPAWN, "page", r#"[".b/view", "--x y"]"#))
            .expect("parses");
        assert_eq!(m.page_terminal("b").unwrap(), [".b/view", "--x y"]);
        assert_eq!(m.page_terminal("other"), None);
        let page = |terminal: &str| ui(API, SPAWN, "page", terminal);
        let inside = "must start with a path inside the plugin";
        rejects(&[
            (
                "before its api_version",
                ui(API - 1, SPAWN, "page", r#"["v"]"#),
                "terminal requires api_version >= ",
            ),
            (
                "without process.spawn",
                ui(API, "", "page", r#"["v"]"#),
                "requires the process.spawn capability",
            ),
            (
                "on another slot",
                ui(API, SPAWN, "card", r#"["v"]"#),
                "only valid on a page slot",
            ),
            ("an absolute path", page(r#"["/bin/sh"]"#), inside),
            ("a parent path", page(r#"["bin/../../x"]"#), inside),
            (
                "text the approval would hide",
                page(r#"["v", "a\u202eb"]"#),
                "must be printable ASCII",
            ),
        ]);
    }

    #[test]
    fn page_files_names_a_folder_inside_the_plugin() {
        let ui = |api: u32, slot: &str, files: &str| {
            let page = if slot == "page" {
                "title = \"B\"\nentry = \"x.html\"\n"
            } else {
                ""
            };
            format!(
                "{HEAD}{api}\n\n[[ui]]\nslot = \"{slot}\"\nid = \"b\"\n{page}files = \"{files}\"\n"
            )
        };
        const API: u32 = PAGE_FILES_API_VERSION;
        let m = PluginManifest::from_toml_str(&ui(API, "page", "dist/b")).expect("parses");
        assert_eq!(m.page_files("b"), Some("dist/b"));
        let inside = "must be a folder inside the plugin";
        rejects(&[
            (
                "before its api_version",
                ui(API - 1, "page", "dist"),
                "files requires api_version >= ",
            ),
            (
                "on another slot",
                ui(API, "card", "dist"),
                "only valid on a page slot",
            ),
            ("a parent", ui(API, "page", "dist/../.."), inside),
            ("an absolute path", ui(API, "page", "/etc"), inside),
            ("the whole plugin", ui(API, "page", "."), inside),
        ]);
    }

    #[test]
    fn web_images_is_asked_for_by_a_page_from_its_api_version() {
        let ui = |api: u32, slot: &str| {
            let page = if slot == "page" {
                "title = \"B\"\nentry = \"x.html\"\n"
            } else {
                ""
            };
            format!(
                "{HEAD}{api}\n\n[[ui]]\nslot = \"{slot}\"\nid = \"b\"\n{page}web_images = true\n"
            )
        };
        const API: u32 = PAGE_WEB_IMAGES_API_VERSION;
        let m = PluginManifest::from_toml_str(&ui(API, "page")).expect("parses");
        assert!(m.page_web_images("b") && !m.page_web_images("other"));
        rejects(&[
            (
                "before its api_version",
                ui(API - 1, "page"),
                "web_images requires api_version >= ",
            ),
            (
                "on another slot",
                ui(API, "card"),
                "only valid on a page slot",
            ),
        ]);
    }

    #[test]
    fn page_visible_when_names_a_declared_bool_setting() {
        const SETTINGS: &str = "\n[[settings]]\nkey = \"desk\"\ntype = \"bool\"\n\n\
            [[settings]]\nkey = \"size\"\ntype = \"integer\"\n";
        let ui = |api: u32, slot: &str, key: &str| {
            let page = if slot == "page" {
                "title = \"B\"\nentry = \"x.html\"\n"
            } else {
                ""
            };
            format!(
                "{HEAD}{api}\n\n[[ui]]\nslot = \"{slot}\"\nid = \"b\"\n{page}visible_when = \"{key}\"\n{SETTINGS}"
            )
        };
        let m = PluginManifest::from_toml_str(&ui(50, "page", "desk")).expect("parses");
        assert_eq!(m.ui[0].visible_when.as_deref(), Some("desk"));
        rejects(&[
            (
                "visible_when before api_version 50",
                ui(49, "page", "desk"),
                "visible_when requires api_version >= 50",
            ),
            (
                "visible_when on another slot",
                ui(50, "card", "desk"),
                "only valid on a page slot",
            ),
            (
                "an undeclared setting",
                ui(50, "page", "nope"),
                "visible_when \"nope\" must name a bool setting",
            ),
            (
                "a setting of another type",
                ui(50, "page", "size"),
                "visible_when \"size\" must name a bool setting",
            ),
            (
                "a setting declared twice",
                ui(50, "page", "desk") + "\n[[settings]]\nkey = \"desk\"\ntype = \"string\"\n",
                "visible_when \"desk\" must name a bool setting",
            ),
        ]);
    }

    #[test]
    fn lazy_is_a_pane_only_opt_in() {
        let pane = |api: u32, extra: &str| {
            format!("{HEAD}{api}\n\n[[ui]]\nslot = \"pane\"\nid = \"p\"\n{extra}")
        };
        let m = PluginManifest::from_toml_str(&pane(29, "lazy = true\n")).expect("parses");
        assert!(m.pane_lazy("p"));
        let m = PluginManifest::from_toml_str(&pane(29, "")).expect("parses");
        assert!(!m.pane_lazy("p"));
        assert!(!m.pane_lazy("other"));
        rejects(&[
            (
                "lazy before api_version 29",
                pane(28, "lazy = true\n"),
                "lazy requires api_version >= 29",
            ),
            (
                "lazy on another slot",
                format!("{HEAD}29\n\n[[ui]]\nslot = \"card\"\nid = \"c\"\nlazy = true\n"),
                "lazy is only valid on a pane slot",
            ),
        ]);
    }

    #[test]
    fn settings_validation_rejects_malformed_declarations() {
        rejects(&[
            (
                "dynamic_select without option_source",
                format!("{HEAD}9\n\n[[settings]]\nkey = \"agent\"\ntype = \"dynamic_select\"\n"),
                "option_source",
            ),
            (
                "dynamic_multi_select field without option_source",
                format!(
                    "{HEAD}11\n\n[[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\n\
                     [[settings.fields]]\nkey = \"projects\"\ntype = \"dynamic_multi_select\"\n"
                ),
                "option_source",
            ),
            (
                "required dynamic_multi_select defaulting to an empty array",
                format!(
                    "{HEAD}11\n\n[[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\ndefault = [ {{ id = \"x\", projects = [] }} ]\n\n\
                     [[settings.fields]]\nkey = \"projects\"\ntype = \"dynamic_multi_select\"\noption_source = \"projects\"\nrequired = true\n"
                ),
                "is required but empty",
            ),
            (
                "object_list field colliding with the item id key",
                format!(
                    "{HEAD}9\n\n[[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\n\
                     [[settings.fields]]\nkey = \"id\"\ntype = \"string\"\n"
                ),
                "collides with the item id key",
            ),
            (
                "depends_on naming a setting that does not exist",
                format!(
                    "{HEAD}9\n\n[[settings]]\nkey = \"agent\"\ntype = \"dynamic_select\"\noption_source = \"acp.agents\"\n\n\
                     [[settings]]\nkey = \"model\"\ntype = \"dynamic_select\"\noption_source = \"acp.models\"\ndepends_on = [\"typo\"]\n"
                ),
                "is not a sibling setting",
            ),
            (
                "acp.models without a depends_on",
                format!(
                    "{HEAD}9\n\n[[settings]]\nkey = \"model\"\ntype = \"dynamic_select\"\noption_source = \"acp.models\"\n"
                ),
                "acp.models/acp.modes require a depends_on",
            ),
            (
                "object_list default outside an integer field's bounds",
                format!(
                    "{HEAD}9\n\n[[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\
                     default = [{{ id = \"j1\", retries = 9 }}]\n\n\
                     [[settings.fields]]\nkey = \"retries\"\ntype = \"integer\"\nmin = 0\nmax = 5\n"
                ),
                "is above max 5",
            ),
            (
                "option_source on a plain type",
                format!(
                    "{HEAD}9\n\n[[settings]]\nkey = \"x\"\ntype = \"string\"\noption_source = \"projects\"\n"
                ),
                "only valid on a dynamic_select",
            ),
            (
                "string_list default not an array of strings",
                format!("{HEAD}14\n\n[[settings]]\nkey = \"tags\"\ntype = \"string_list\"\ndefault = \"nope\"\n"),
                "does not match type",
            ),
            (
                "string_list item field default not an array of strings",
                format!(
                    "{HEAD}14\n\n[[settings]]\nkey = \"jobs\"\ntype = \"object_list\"\nitem_id_key = \"id\"\n\
                     default = [{{ id = \"j1\", tags = \"nope\" }}]\n\n\
                     [[settings.fields]]\nkey = \"tags\"\ntype = \"string_list\"\n"
                ),
                "does not match type",
            ),
        ]);
    }

    #[test]
    fn open_ui_link_action_needs_the_capability_and_one_declared_session_slot() {
        let m = PluginManifest::from_toml_str(&open_ui_link_toml(
            6,
            "\"browser_open\"",
            "row-column",
            "row-column",
        ))
        .expect("manifest parses");
        assert!(matches!(
            m.commands[0].action,
            Some(ClientAction::OpenUiLink { .. })
        ));

        rejects(&[
            (
                "without the browser_open capability",
                open_ui_link_toml(6, "", "row-column", "row-column"),
                "browser_open",
            ),
            (
                "below api_version 6",
                open_ui_link_toml(5, "\"browser_open\"", "row-column", "row-column"),
                "api_version",
            ),
            (
                "on a global slot",
                open_ui_link_toml(6, "\"browser_open\"", "status-bar", "status-bar"),
                "per-session",
            ),
            (
                "naming a slot the manifest never declares",
                open_ui_link_toml(6, "\"browser_open\"", "row-badge", "row-column"),
                "exactly one ui slot",
            ),
            (
                "naming a slot declared twice",
                "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\napi_version = 6\ncapabilities = [\"browser_open\"]\n\n\
                 [[ui]]\nslot = \"row-column\"\nid = \"link\"\n\n[[ui]]\nslot = \"row-column\"\nid = \"link\"\n\n\
                 [[commands]]\nid = \"open\"\n[commands.action]\nkind = \"open-ui-link\"\nslot = \"row-column\"\nid = \"link\"\n".to_string(),
                "exactly one ui slot",
            ),
        ]);
    }

    #[test]
    fn cli_command_opt_in_requires_its_api_version_and_no_client_action() {
        let commands = "[[commands]]\nid = \"repo.status\"\ncli = \"daemon\"\n";
        let action = open_ui_link_toml(75, "\"browser_open\"", "row-badge", "row-badge");
        rejects(&[
            (
                "CLI before API 75",
                format!("{HEAD}74\n{commands}"),
                "cli requires api_version >= 75",
            ),
            (
                "CLI identity that cannot be passed before --",
                format!("{HEAD}75\n{}", commands.replace("repo.status", "--status")),
                "id cannot start with '-'",
            ),
            (
                "CLI with an action",
                action.replace("[commands.action]", "cli = \"session\"\n[commands.action]"),
                "cli cannot be used with a client action",
            ),
        ]);
        for (text, context) in [
            ("daemon", CommandCliContext::Daemon),
            ("session", CommandCliContext::Session),
        ] {
            let manifest = PluginManifest::from_toml_str(&format!(
                "{HEAD}75\n{}",
                commands.replace("daemon", text)
            ))
            .unwrap();
            assert_eq!(manifest.commands[0].cli, Some(context));
        }
    }

    fn grouped_commands_toml(api_version: u32, groups: &str, commands: &str) -> String {
        format!("{HEAD}{api_version}\n\n{groups}{commands}")
    }

    #[test]
    fn command_groups_require_api_27_and_a_declared_id() {
        let group = "[[command_groups]]\nid = \"linear\"\n\n";
        let nested = "[[commands]]\nid = \"refresh\"\ngroup = \"linear\"\n";
        rejects(&[
            (
                "a group before api_version 27",
                grouped_commands_toml(26, group, ""),
                "command_groups require api_version >= 27",
            ),
            (
                "a nested command before api_version 27",
                grouped_commands_toml(26, group, nested),
                "commands[0].group requires api_version >= 27",
            ),
            (
                "a group id that is not a bare verb",
                grouped_commands_toml(27, "[[command_groups]]\nid = \"Linear Issue\"\n\n", ""),
                "bare lowercase CLI verb",
            ),
            (
                "a repeated group id",
                grouped_commands_toml(27, &format!("{group}{group}"), ""),
                "must not repeat id",
            ),
            (
                "a group named like clap's help subcommand",
                grouped_commands_toml(27, "[[command_groups]]\nid = \"help\"\n\n", ""),
                "is clap's own subcommand",
            ),
            (
                "a command naming an undeclared group",
                grouped_commands_toml(
                    27,
                    group,
                    "[[commands]]\nid = \"refresh\"\ngroup = \"github\"\n",
                ),
                "does not match any declared command_groups id",
            ),
            (
                "a grouped command id that is not a bare leaf",
                grouped_commands_toml(
                    27,
                    group,
                    "[[commands]]\nid = \"linear.refresh\"\ngroup = \"linear\"\n",
                ),
                "bare lowercase CLI verb when it names a group",
            ),
            (
                "a grouped command named like clap's help subcommand",
                grouped_commands_toml(
                    27,
                    group,
                    "[[commands]]\nid = \"help\"\ngroup = \"linear\"\n",
                ),
                "cannot be a grouped command id",
            ),
            (
                "two groups publishing the same command id",
                grouped_commands_toml(
                    27,
                    &format!("{group}[[command_groups]]\nid = \"github\"\n\n"),
                    "[[commands]]\nid = \"refresh\"\ngroup = \"linear\"\n\n\
                     [[commands]]\nid = \"refresh\"\ngroup = \"github\"\n",
                ),
                "commands must not repeat id",
            ),
        ]);
    }
}
