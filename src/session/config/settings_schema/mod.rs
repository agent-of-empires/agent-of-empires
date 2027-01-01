//! The settings schema: field descriptors emitted by `#[derive(SettingsSection)]`
//! that drive the TUI, web dashboard, server validation, and override merging.
//! See docs/development/adding-settings.md.

use serde::{Deserialize, Serialize};

pub mod layout;
mod merge;
mod plugin;
mod policy;
mod registry;
mod resolved;
mod validate;

pub use layout::{
    page_for_descriptor, resolve_page_id, settings_page, tui_page_for_descriptor, SettingsGroup,
    SettingsPage, SETTINGS_GROUPS, SLEEP_FIELDS, TRASH_FIELDS,
};
pub use merge::{apply_changed_leaves, clear_path, merge_json, resolve_string_sets};
pub use plugin::{
    plugin_field_descriptors, plugin_section_id, resolve_plugin_setting, rewrite_plugin_sections,
    section_plugin_id, storage_leaf as plugin_storage_leaf, storage_value as plugin_storage_value,
    validate_project_plugin_setting, PluginSettingSource, PLUGIN_CATEGORY, PLUGIN_SECTION_PREFIX,
};
pub use policy::{strip_local_only, validate_patch, validate_patch_with, PatchRejection, Scope};
pub use registry::{descriptor, runtime_schema, schema, schema_ref, section_in_schema};
pub use resolved::{resolve, resolve_all, Candidate, ResolvedSetting, SettingSource};
pub use validate::{validate_value, ValidationError};

/// The unit a number setting is stored in. Clients may show time and sizes in a larger unit, but save in this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberUnit {
    Seconds,
    Minutes,
    Mib,
    Percent,
    Columns,
    Rows,
    Events,
    /// systemd tasks: processes and their threads.
    Tasks,
    Sessions,
    Files,
    Lines,
}

impl NumberUnit {
    /// The word shown after a stored value.
    pub fn label(self) -> &'static str {
        match self {
            Self::Seconds => "sec",
            Self::Minutes => "min",
            Self::Mib => "MiB",
            Self::Percent => "%",
            Self::Columns => "columns",
            Self::Rows => "rows",
            Self::Events => "events",
            Self::Tasks => "tasks",
            Self::Sessions => "Sessions",
            Self::Files => "files",
            Self::Lines => "lines",
        }
    }
}

/// An OS a setting works on, for a setting that does nothing elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Macos,
    Linux,
}

/// What a stored 0 means for a number setting whose 0 is not an amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZeroMeaning {
    /// The feature is off.
    Off,
    /// There is no limit.
    Unlimited,
    /// Kept forever.
    Forever,
    /// The built-in default applies.
    Default,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WidgetKind {
    Toggle,
    Text {
        #[serde(default)]
        multiline: bool,
        #[serde(default)]
        mono: bool,
    },
    /// Clearing it stores null.
    OptionalText {
        #[serde(default)]
        mono: bool,
    },
    /// Bounds are advisory; [`ValidationKind`] is the server gate.
    Number {
        #[serde(skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
        /// The unit the value is stored in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<NumberUnit>,
        /// What a stored 0 means, when it is not an ordinary amount.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zero: Option<ZeroMeaning>,
        /// The value a client fills in when it leaves `zero`, in the stored unit; unset uses the default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_default: Option<i64>,
    },
    Slider {
        min: i64,
        max: i64,
        step: i64,
    },
    Select {
        options: Vec<SelectOption>,
    },
    List,
    /// Choices resolved by the host at render time, parameterized by sibling `depends_on` fields.
    DynamicSelect {
        source: OptionSource,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        depends_on: Vec<String>,
    },
    /// Items are objects with a stable id under `id_field`; one level deep.
    ObjectList {
        id_field: String,
        fields: Vec<ObjectFieldDescriptor>,
        #[serde(skip_serializing_if = "Option::is_none")]
        min_items: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_items: Option<u32>,
    },
    Cron,
    /// A bespoke widget registered under `id` on both the web and TUI.
    Custom {
        id: String,
    },
}

/// Mirrors `aoe_plugin_api::OptionSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionSource {
    AcpAgents,
    AcpModels,
    AcpModes,
    Projects,
    Groups,
}

impl From<aoe_plugin_api::OptionSource> for OptionSource {
    fn from(s: aoe_plugin_api::OptionSource) -> Self {
        use aoe_plugin_api::OptionSource as A;
        match s {
            A::AcpAgents => Self::AcpAgents,
            A::AcpModels => Self::AcpModels,
            A::AcpModes => Self::AcpModes,
            A::Projects => Self::Projects,
            A::Groups => Self::Groups,
        }
    }
}

/// A field of a [`WidgetKind::ObjectList`] item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectFieldDescriptor {
    pub field: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub required: bool,
    pub widget: ObjectFieldWidget,
    pub validation: ValidationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
}

/// A subset of [`WidgetKind`] without object lists, keeping the schema non-recursive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObjectFieldWidget {
    Toggle,
    Text {
        #[serde(default)]
        multiline: bool,
        #[serde(default)]
        mono: bool,
    },
    Number {
        #[serde(skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
    },
    Select {
        options: Vec<SelectOption>,
    },
    DynamicSelect {
        source: OptionSource,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        depends_on: Vec<String>,
    },
    /// Stores an array of chosen option values.
    DynamicMultiSelect {
        source: OptionSource,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        depends_on: Vec<String>,
    },
    Cron,
    /// A freeform, per-line-validated list of user-typed strings.
    List,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
    /// What choosing this option does; lets a client draw it as a radio row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[cfg(test)]
struct EnumVariantsProbe<'a> {
    variants: &'a mut Option<&'static [&'static str]>,
}

#[cfg(test)]
impl<'de> serde::Deserializer<'de> for EnumVariantsProbe<'_> {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom("enum variants probe"))
    }

    fn deserialize_enum<V: serde::de::Visitor<'de>>(
        self,
        _: &'static str,
        variants: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        *self.variants = Some(variants);
        Err(serde::de::Error::custom("enum variants probe"))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct
        map struct identifier ignored_any
    }
}

#[cfg(test)]
pub(crate) fn assert_select_options<T: serde::de::DeserializeOwned>(
    _: &T,
    widget: &WidgetKind,
    path: &str,
) {
    use crate::logging::LogLevel;
    use crate::session::config::FunnelPort;
    use std::any::type_name;

    let WidgetKind::Select { options } = widget else {
        panic!("{path} is not a Select widget");
    };
    let mut variants = None;
    // The probe captures the enum domain before intentionally refusing a value.
    _ = T::deserialize(EnumVariantsProbe {
        variants: &mut variants,
    });
    let mut expected: Vec<String> = if let Some(variants) = variants {
        variants.iter().map(|value| (*value).to_string()).collect()
    } else if type_name::<T>() == type_name::<String>() && path == "logging.default_level" {
        LogLevel::ALL
            .iter()
            .map(|level| level.as_str().to_string())
            .collect()
    } else if type_name::<T>() == type_name::<FunnelPort>() {
        // FunnelPort's custom Deserialize uses deserialize_any instead of deserialize_enum.
        FunnelPort::ALL
            .into_iter()
            .map(
                |port| match serde_json::to_value(port).expect("serialize Funnel port") {
                    serde_json::Value::String(value) => value,
                    _ => panic!("{path} Funnel port must serialize as a string"),
                },
            )
            .collect()
    } else {
        panic!(
            "{path}: Select type {} needs an explicit domain check",
            type_name::<T>()
        );
    };
    let mut declared: Vec<_> = options.iter().map(|option| option.value.as_str()).collect();
    declared.sort_unstable();
    expected.sort_unstable();
    assert_eq!(
        declared, expected,
        "{path}: declared Select options differ from the backing type's domain"
    );
}

impl SelectOption {
    pub fn new(value: &str, label: &str) -> Self {
        Self {
            value: value.to_string(),
            label: label.to_string(),
            description: None,
        }
    }

    pub fn described(value: &str, label: &str, description: &str) -> Self {
        Self {
            description: Some(description.to_string()),
            ..Self::new(value, label)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum WebWritePolicy {
    Allow,
    /// Needs passphrase elevation.
    RequiresElevation {
        reason: String,
    },
    /// A host execution surface the server never accepts from the web.
    LocalOnly {
        reason: String,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RepoPolicy {
    Allow,
    /// Default, so an undescribed field fails closed.
    #[default]
    Deny,
}

/// Server-authoritative validation applied before a value is merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum ValidationKind {
    None,
    /// Inclusive bounds.
    RangeU64 {
        min: u64,
        max: Option<u64>,
    },
    /// Non-empty after trimming.
    NonEmptyString,
    /// Any JSON string; type-only check for host-resolved values.
    #[serde(rename = "str")]
    StringValue,
    /// Any array of strings; type-only check for host-resolved values.
    #[serde(rename = "str_list")]
    StringListValue,
    /// A list of strings whose order has no meaning: the whole list, or `{add, remove}`.
    StringSet,
    #[serde(rename = "bool")]
    BoolValue,
    /// Signed inclusive range with optional bounds.
    RangeI64 {
        min: Option<i64>,
        max: Option<i64>,
    },
    /// Docker memory-limit grammar (`512m`, `2g`); empty allowed.
    MemoryLimit,
    /// `host:container[:options]` entries.
    VolumeList,
    /// Bare `KEY` or `KEY=VALUE` entries.
    EnvList,
    /// `host:container` numeric port entries.
    PortMappingList,
    /// `Name=https://host` entries, without a path, query or credentials, each on its own host name.
    ServerList,
    /// Relative workspace paths or globs: no `:`, `..`, absolute paths, or NUL.
    VolumeIgnoreList,
    CapabilityList,
    SecurityOptList,
    /// Empty, `none`, `bridge`, or a named network; `host` would defeat isolation.
    Network,
    /// A systemd slice unit name ending in `.slice`.
    SystemdSlice,
    /// A closed set, for plugin selects (core selects carry options in the widget).
    OneOf {
        options: Vec<String>,
    },
    /// A 5-field cron expression in the plugin scheduler's `croner` dialect.
    Cron,
    /// Item count, unique non-empty ids, declared and required fields, and each field's own rule.
    ObjectList {
        id_field: String,
        fields: Vec<ObjectFieldDescriptor>,
        min_items: Option<u32>,
        max_items: Option<u32>,
    },
}

/// One configurable field, emitted by the `SettingsSection` derive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldDescriptor {
    /// The `[section]` table in `config.toml` and the profile override key.
    pub section: String,
    pub field: String,
    /// Additional grouping text for command-palette search.
    pub category: String,
    pub label: String,
    pub description: String,
    /// One user-facing line for the row; the doc-comment `description` stays for developers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Shared Settings page id overriding the section's page; unknown ids fall back to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_tab: Option<String>,
    pub widget: WidgetKind,
    pub web_write: WebWritePolicy,
    #[serde(skip)]
    pub repo_policy: RepoPolicy,
    /// `false` for global-only fields.
    pub profile_overridable: bool,
    pub validation: ValidationKind,
    /// Shown under an "Advanced" fold on both surfaces.
    #[serde(default)]
    pub advanced: bool,
    /// Read only by the TUI; the web folds it apart from dashboard settings.
    #[serde(default)]
    pub tui_only: bool,
    /// Read only by the web dashboard; both surfaces tag it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_only: bool,
    /// Read once when an AoE process starts, so a change applies after AoE
    /// restarts; both surfaces tag it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart: bool,
    /// The OSes it works on; empty means all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<Platform>,
    /// Plugin fields: the manifest default. Core fields: the section's `Default` value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    /// Plugin field that can also be set per registered project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub per_project: bool,
}

impl FieldDescriptor {
    /// `section.field`, the stable id in the web payload.
    pub fn path(&self) -> String {
        format!("{}.{}", self.section, self.field)
    }
}

#[cfg(test)]
mod select_domain_tests {
    use super::*;

    #[test]
    fn logging_select_requires_every_level() {
        use crate::session::config::LoggingConfig;

        let field = LoggingConfig::settings_descriptors()
            .into_iter()
            .find(|field| field.field == "default_level")
            .expect("logging.default_level descriptor");
        let WidgetKind::Select { options } = field.widget else {
            panic!("logging.default_level must be a Select");
        };
        let default = LoggingConfig::default().default_level;
        for (index, omitted) in options.iter().enumerate() {
            let mut incomplete = options.clone();
            incomplete.remove(index);
            let widget = WidgetKind::Select {
                options: incomplete,
            };
            let result = std::panic::catch_unwind(|| {
                assert_select_options(&default, &widget, "logging.default_level");
            });
            assert!(result.is_err(), "accepted without {}", omitted.value);
        }
    }

    #[test]
    fn select_options_require_the_complete_serde_domain() {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Choice {
            Default,
            Other,
        }

        for (values, accepted) in [
            (&["default", "other"][..], true),
            (&["default"][..], false),
            (&["other"][..], false),
            (&["default", "other", "invalid"][..], false),
        ] {
            let widget = WidgetKind::Select {
                options: values
                    .iter()
                    .map(|value| SelectOption::new(value, value))
                    .collect(),
            };
            let result = std::panic::catch_unwind(|| {
                assert_select_options(&Choice::Default, &widget, "test.choice");
            });
            assert_eq!(result.is_ok(), accepted, "declared options: {values:?}");
        }
    }
}
