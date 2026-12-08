//! Plugin settings as virtual schema sections.
//!
//! A plugin's declared settings render through the same generic schema path as
//! core settings, under a virtual section id `plugin:<id>`. The API, validation,
//! TUI, and web all speak that flat `plugin:<id>.<key>` shape; only the disk
//! storage differs (a plugin value lives in `plugins.<id>.settings.<key>` in the
//! serialized `Config`). That section-id to storage-path translation is the one
//! thing that lives here, so no consumer scatters `starts_with("plugin:")`
//! checks of its own.

use aoe_plugin_api::{SettingContribution, SettingType};
use serde_json::{json, Value};

use super::{
    FieldDescriptor, ObjectFieldDescriptor, ObjectFieldWidget, OptionSource as SchemaOptionSource,
    RepoPolicy, SelectOption, ValidationKind, WebWritePolicy, WidgetKind,
};

/// Prefix marking a virtual plugin settings section.
pub const PLUGIN_SECTION_PREFIX: &str = "plugin:";

/// TUI category / web tab plugin settings sit under.
pub const PLUGIN_CATEGORY: &str = "Plugins";

/// The virtual schema section id for a plugin's settings.
pub fn plugin_section_id(plugin_id: &str) -> String {
    format!("{PLUGIN_SECTION_PREFIX}{plugin_id}")
}

/// The plugin id if `section` is a virtual plugin settings section.
pub fn section_plugin_id(section: &str) -> Option<&str> {
    section.strip_prefix(PLUGIN_SECTION_PREFIX)
}

/// Read a plugin setting's stored value from a serialized `Config` JSON value
/// (`plugins.<id>.settings.<field>`).
pub fn storage_value<'a>(root: &'a Value, plugin_id: &str, field: &str) -> Option<&'a Value> {
    root.get("plugins")?
        .get(plugin_id)?
        .get("settings")?
        .get(field)
}

/// The nested `Config`-shaped leaf that writes a plugin setting:
/// `{"plugins": {"<id>": {"settings": {"<field>": leaf}}}}`.
pub fn storage_leaf(plugin_id: &str, field: &str, leaf: Value) -> Value {
    json!({ "plugins": { plugin_id: { "settings": { field: leaf } } } })
}

/// Where a resolved plugin setting value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSettingSource {
    Project,
    Global,
    Default,
}

impl PluginSettingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PluginSettingSource::Project => "project",
            PluginSettingSource::Global => "global",
            PluginSettingSource::Default => "default",
        }
    }
}

/// Resolve a plugin setting: the project's value, then the global value, then the
/// declared default. A `per_project` setting is the only one with a project layer
/// or a default fallback; any other key reads the global value as stored.
pub fn resolve_plugin_setting(
    plugin_id: &str,
    key: &str,
    decl: Option<&SettingContribution>,
    project: Option<&crate::session::Project>,
    global: Option<Value>,
) -> Option<(Value, PluginSettingSource)> {
    let Some(decl) = decl.filter(|d| d.per_project) else {
        return global.map(|v| (v, PluginSettingSource::Global));
    };
    project
        .and_then(|p| p.overrides.plugin_settings.get(plugin_id)?.get(key))
        .filter(|v| !v.is_null())
        .map(|v| (v.clone(), PluginSettingSource::Project))
        .or_else(|| global.map(|v| (v, PluginSettingSource::Global)))
        .or_else(|| {
            let default = serde_json::to_value(decl.default.as_ref()?).ok()?;
            Some((default, PluginSettingSource::Default))
        })
}

/// Check a per-project value against its manifest declaration, with the same
/// validation a global write gets. `decl` is the plugin's setting for `key`, if any.
pub fn validate_project_plugin_setting(
    plugin_id: &str,
    key: &str,
    decl: Option<&SettingContribution>,
    value: &Value,
) -> Result<(), String> {
    let decl = decl
        .filter(|d| d.per_project)
        .ok_or_else(|| format!("{plugin_id}.{key} is not a per-project setting"))?;
    let descriptor = plugin_field_descriptors(plugin_id, std::slice::from_ref(decl))
        .pop()
        .expect("one declaration yields one descriptor");
    super::validate_value(&descriptor.validation, value)
        .map_err(|e| format!("{plugin_id}.{key}: {e}"))
}

/// Rewrite a settings PATCH body in place: every top-level `plugin:<id>`
/// section is folded into `plugins.<id>.settings.*`, matching on-disk storage.
/// Core sections are left untouched. Call after validation, before merge.
pub fn rewrite_plugin_sections(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let plugin_keys: Vec<String> = obj
        .keys()
        .filter(|k| k.starts_with(PLUGIN_SECTION_PREFIX))
        .cloned()
        .collect();
    if plugin_keys.is_empty() {
        return;
    }
    // Pull each plugin section out, remembering its id, then fold them into the
    // `plugins.<id>.settings` subtree. One mutable borrow of `obj` throughout.
    let mut sections = Vec::new();
    for key in plugin_keys {
        if let Some(section) = obj.remove(&key) {
            let id = key[PLUGIN_SECTION_PREFIX.len()..].to_string();
            sections.push((id, section));
        }
    }
    let plugins = obj
        .entry("plugins".to_string())
        .or_insert_with(|| json!({}));
    let Some(plugins) = plugins.as_object_mut() else {
        return;
    };
    for (id, section) in sections {
        let entry = plugins.entry(id).or_insert_with(|| json!({}));
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        let settings = entry
            .entry("settings".to_string())
            .or_insert_with(|| json!({}));
        if let (Some(settings), Some(section)) = (settings.as_object_mut(), section.as_object()) {
            for (k, v) in section {
                settings.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Build the schema descriptors for one plugin's declared settings.
pub fn plugin_field_descriptors(
    plugin_id: &str,
    settings: &[SettingContribution],
) -> Vec<FieldDescriptor> {
    let section = plugin_section_id(plugin_id);
    settings
        .iter()
        .map(|s| {
            let (widget, validation) = widget_and_validation(s);
            FieldDescriptor {
                section: section.clone(),
                field: s.key.clone(),
                category: PLUGIN_CATEGORY.to_string(),
                label: if s.label.is_empty() {
                    s.key.clone()
                } else {
                    s.label.clone()
                },
                description: s.description.clone(),
                summary: None,
                web_tab: None,
                widget,
                // Plugin settings are not host-execution surfaces; the settings
                // PATCH endpoint is already elevation-gated by the auth layer.
                web_write: WebWritePolicy::Allow,
                // Plugin sections are not repo-overridable.
                repo_policy: RepoPolicy::Deny,
                // Plugin settings are global, with no profile override.
                profile_overridable: false,
                validation,
                advanced: s.advanced,
                tui_only: false,
                web_only: false,
                restart: false,
                default: s
                    .default
                    .as_ref()
                    .and_then(|t| serde_json::to_value(t).ok()),
                per_project: s.per_project,
            }
        })
        .collect()
}

fn widget_and_validation(s: &SettingContribution) -> (WidgetKind, ValidationKind) {
    match s.value_type {
        SettingType::Bool => (WidgetKind::Toggle, ValidationKind::None),
        SettingType::String => (
            WidgetKind::Text {
                multiline: s.multiline,
                mono: false,
            },
            ValidationKind::None,
        ),
        SettingType::Integer => {
            let widget = WidgetKind::Number {
                min: s.min,
                max: s.max,
            };
            // RangeU64 is the only integer gate the host has; use it when the
            // declared bounds are non-negative (the common plugin counter
            // case), otherwise leave it ungated rather than misreport a signed
            // range.
            let validation = if s.min.unwrap_or(0) >= 0 && s.max.unwrap_or(0) >= 0 {
                ValidationKind::RangeU64 {
                    min: s.min.unwrap_or(0) as u64,
                    max: s.max.map(|m| m as u64),
                }
            } else {
                ValidationKind::None
            };
            (widget, validation)
        }
        SettingType::Select => (
            WidgetKind::Select {
                options: s.options.iter().map(|o| SelectOption::new(o, o)).collect(),
            },
            // Gate the value against the declared options server-side so an
            // off-menu value can never reach storage.
            ValidationKind::OneOf {
                options: s.options.clone(),
            },
        ),
        SettingType::DynamicSelect => (
            WidgetKind::DynamicSelect {
                // Manifest validation guarantees a source on a dynamic_select;
                // default to acp.agents defensively rather than panic.
                source: s
                    .option_source
                    .map(SchemaOptionSource::from)
                    .unwrap_or(SchemaOptionSource::AcpAgents),
                depends_on: s.depends_on.clone(),
            },
            // Options are host-resolved and revalidated at sessions.create; the
            // settings-write gate only enforces that a chosen value is a string
            // (never a number/object smuggled past widget metadata).
            ValidationKind::StringValue,
        ),
        SettingType::Cron => (WidgetKind::Cron, ValidationKind::Cron),
        SettingType::StringList => (WidgetKind::List, ValidationKind::StringListValue),
        SettingType::ObjectList => {
            let fields: Vec<ObjectFieldDescriptor> =
                s.fields.iter().map(object_field_descriptor).collect();
            let id_field = s.item_id_key.clone().unwrap_or_else(|| "_id".to_string());
            (
                WidgetKind::ObjectList {
                    id_field: id_field.clone(),
                    fields: fields.clone(),
                    min_items: s.min_items,
                    max_items: s.max_items,
                },
                ValidationKind::ObjectList {
                    id_field,
                    fields,
                    min_items: s.min_items,
                    max_items: s.max_items,
                },
            )
        }
    }
}

/// Map one manifest object-list item field to its runtime descriptor. The
/// widget cannot be an object list, so the mapping is total and non-recursive.
fn object_field_descriptor(f: &aoe_plugin_api::ObjectFieldContribution) -> ObjectFieldDescriptor {
    use aoe_plugin_api::ObjectFieldType as T;
    let (widget, validation) = match f.value_type {
        T::Bool => (ObjectFieldWidget::Toggle, ValidationKind::BoolValue),
        T::String => (
            ObjectFieldWidget::Text {
                multiline: f.multiline,
                mono: false,
            },
            if f.required {
                ValidationKind::NonEmptyString
            } else {
                ValidationKind::StringValue
            },
        ),
        T::Integer => (
            ObjectFieldWidget::Number {
                min: f.min,
                max: f.max,
            },
            if f.min.unwrap_or(0) >= 0 && f.max.unwrap_or(0) >= 0 {
                ValidationKind::RangeU64 {
                    min: f.min.unwrap_or(0) as u64,
                    max: f.max.map(|m| m as u64),
                }
            } else {
                // Bounds go negative; RangeU64 cannot express them.
                ValidationKind::RangeI64 {
                    min: f.min,
                    max: f.max,
                }
            },
        ),
        T::Select => (
            ObjectFieldWidget::Select {
                options: f.options.iter().map(|o| SelectOption::new(o, o)).collect(),
            },
            ValidationKind::OneOf {
                options: f.options.clone(),
            },
        ),
        T::DynamicSelect => (
            ObjectFieldWidget::DynamicSelect {
                source: f
                    .option_source
                    .map(SchemaOptionSource::from)
                    .unwrap_or(SchemaOptionSource::AcpAgents),
                depends_on: f.depends_on.clone(),
            },
            // Host-resolved + revalidated at sessions.create; non-empty when
            // required, otherwise just enforce the string type.
            if f.required {
                ValidationKind::NonEmptyString
            } else {
                ValidationKind::StringValue
            },
        ),
        T::DynamicMultiSelect => (
            ObjectFieldWidget::DynamicMultiSelect {
                source: f
                    .option_source
                    .map(SchemaOptionSource::from)
                    .unwrap_or(SchemaOptionSource::Projects),
                depends_on: f.depends_on.clone(),
            },
            // Host-resolved list, revalidated at sessions.create; enforce only
            // the array-of-strings shape here.
            ValidationKind::StringListValue,
        ),
        T::Cron => (ObjectFieldWidget::Cron, ValidationKind::Cron),
        T::StringList => (ObjectFieldWidget::List, ValidationKind::StringListValue),
    };
    ObjectFieldDescriptor {
        field: f.key.clone(),
        label: if f.label.is_empty() {
            f.key.clone()
        } else {
            f.label.clone()
        },
        description: f.description.clone(),
        required: f.required,
        widget,
        validation,
        default: f
            .default
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrib(key: &str, ty: SettingType) -> SettingContribution {
        SettingContribution {
            key: key.to_string(),
            label: String::new(),
            description: String::new(),
            value_type: ty,
            options: Vec::new(),
            min: None,
            max: None,
            default: None,
            advanced: false,
            multiline: false,
            option_source: None,
            depends_on: Vec::new(),
            fields: Vec::new(),
            item_id_key: None,
            min_items: None,
            max_items: None,
            per_project: false,
        }
    }

    #[test]
    fn descriptors_map_types_to_widgets() {
        let mut s_int = contrib("retries", SettingType::Integer);
        s_int.min = Some(0);
        s_int.max = Some(9);
        s_int.default = Some(toml::Value::Integer(3));
        let descs = plugin_field_descriptors(
            "acme.kit",
            &[
                contrib("on", SettingType::Bool),
                contrib("name", SettingType::String),
                s_int,
                SettingContribution {
                    options: vec!["a".into(), "b".into()],
                    ..contrib("mode", SettingType::Select)
                },
            ],
        );
        assert_eq!(descs[0].section, "plugin:acme.kit");
        assert!(matches!(descs[0].widget, WidgetKind::Toggle));
        assert!(matches!(descs[1].widget, WidgetKind::Text { .. }));
        assert!(matches!(
            descs[2].widget,
            WidgetKind::Number {
                min: Some(0),
                max: Some(9)
            }
        ));
        assert!(matches!(
            descs[2].validation,
            ValidationKind::RangeU64 {
                min: 0,
                max: Some(9)
            }
        ));
        assert_eq!(descs[2].default, Some(serde_json::json!(3)));
        assert!(matches!(descs[3].widget, WidgetKind::Select { .. }));
        // Label falls back to the key when unset.
        assert_eq!(descs[0].label, "on");
        // Plugin settings are global.
        assert!(!descs[0].profile_overridable);
    }

    #[test]
    fn string_list_maps_to_list_widget_and_rejects_non_string_arrays() {
        let item_field = aoe_plugin_api::ObjectFieldContribution {
            key: "match".to_string(),
            label: String::new(),
            description: String::new(),
            value_type: aoe_plugin_api::ObjectFieldType::StringList,
            required: true,
            multiline: false,
            options: Vec::new(),
            min: None,
            max: None,
            default: None,
            option_source: None,
            depends_on: Vec::new(),
        };
        let list = SettingContribution {
            fields: vec![item_field],
            item_id_key: Some("id".to_string()),
            ..contrib("snooze", SettingType::ObjectList)
        };
        let descs = plugin_field_descriptors(
            "acme.kit",
            &[contrib("tags", SettingType::StringList), list],
        );
        assert_eq!(descs[0].widget, WidgetKind::List);
        assert_eq!(descs[0].validation, ValidationKind::StringListValue);
        let WidgetKind::ObjectList { fields, .. } = &descs[1].widget else {
            panic!("expected object list");
        };
        assert_eq!(fields[0].widget, ObjectFieldWidget::List);

        let validate = |body: &Value| {
            super::super::validate_patch_with(&descs, body, super::super::Scope::Global, true)
        };
        assert!(validate(&json!({ "plugin:acme.kit": { "tags": ["a", "b"] } })).is_ok());
        for bad in [
            json!({ "plugin:acme.kit": { "tags": "a" } }),
            json!({ "plugin:acme.kit": { "tags": ["a", 1] } }),
            json!({ "plugin:acme.kit": { "snooze": [{ "id": "1", "match": [2] }] } }),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plugin_patch_validates_then_rewrites_to_storage() {
        // A plugin section validates against runtime descriptors through the
        // same gate as core, then folds into its storage path before merge.
        let mut s_int = contrib("retries", SettingType::Integer);
        s_int.min = Some(0);
        s_int.max = Some(5);
        let select = SettingContribution {
            options: vec!["fast".into(), "slow".into()],
            ..contrib("mode", SettingType::Select)
        };
        let descriptors = plugin_field_descriptors("acme.kit", &[s_int, select]);
        let validate = |body: &Value| {
            super::super::validate_patch_with(&descriptors, body, super::super::Scope::Global, true)
        };

        let good = json!({ "plugin:acme.kit": { "retries": 4, "mode": "fast" } });
        assert!(validate(&good).is_ok());
        for bad in [
            // Out of the derived RangeU64 range.
            json!({ "plugin:acme.kit": { "retries": 9 } }),
            json!({ "plugin:acme.kit": { "nope": 1 } }),
            // Off-menu select value.
            json!({ "plugin:acme.kit": { "mode": "turbo" } }),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }

        let mut body = good;
        rewrite_plugin_sections(&mut body);
        assert!(body.get("plugin:acme.kit").is_none());
        assert_eq!(body["plugins"]["acme.kit"]["settings"]["retries"], json!(4));
    }
    #[test]
    fn plugin_setting_resolves_project_then_global_then_default() {
        let mut project =
            crate::session::Project::new("p", "/tmp/p", crate::session::ProjectScope::Global);
        project
            .overrides
            .set_plugin_setting("acme.kit", "depth", Some(json!(7)));
        let per_project = SettingContribution {
            per_project: true,
            default: Some(toml::Value::Integer(1)),
            ..contrib("depth", SettingType::Integer)
        };
        let global_only = SettingContribution {
            default: Some(toml::Value::Integer(1)),
            ..contrib("depth", SettingType::Integer)
        };
        let resolve = |decl, project, global| {
            resolve_plugin_setting("acme.kit", "depth", decl, project, global)
                .map(|(v, s)| (v, s.as_str()))
        };

        let mut nulled = project.clone();
        nulled
            .overrides
            .set_plugin_setting("acme.kit", "depth", Some(serde_json::Value::Null));

        let cases = [
            (
                "a stored null inherits",
                resolve(Some(&per_project), Some(&nulled), Some(json!(3))),
                Some((json!(3), "global")),
            ),
            (
                "project wins",
                resolve(Some(&per_project), Some(&project), Some(json!(3))),
                Some((json!(7), "project")),
            ),
            (
                "global without project",
                resolve(Some(&per_project), None, Some(json!(3))),
                Some((json!(3), "global")),
            ),
            (
                "default last",
                resolve(Some(&per_project), None, None),
                Some((json!(1), "default")),
            ),
            (
                "flag off ignores project and default",
                resolve(Some(&global_only), Some(&project), None),
                None,
            ),
            (
                "flag off reads global",
                resolve(Some(&global_only), Some(&project), Some(json!(3))),
                Some((json!(3), "global")),
            ),
            (
                "undeclared key reads global",
                resolve(None, Some(&project), Some(json!(3))),
                Some((json!(3), "global")),
            ),
        ];
        for (label, got, want) in cases {
            assert_eq!(got, want, "{label}");
        }
    }

    #[test]
    fn project_value_is_validated_like_a_global_one() {
        let mut depth = contrib("depth", SettingType::Integer);
        depth.per_project = true;
        depth.max = Some(5);
        let global_only = contrib("other", SettingType::Integer);
        let check =
            |decl, key, value| validate_project_plugin_setting("acme.kit", key, decl, &value);

        assert!(check(Some(&depth), "depth", json!(3)).is_ok());
        assert!(check(Some(&depth), "depth", json!(9)).is_err());
        assert!(check(Some(&depth), "depth", json!("x")).is_err());
        assert!(check(Some(&global_only), "other", json!(1)).is_err());
        assert!(check(None, "missing", json!(1)).is_err());
    }

    #[test]
    fn plugin_descriptor_carries_per_project_flag() {
        let per_project = SettingContribution {
            per_project: true,
            ..contrib("depth", SettingType::Integer)
        };
        let descs = plugin_field_descriptors(
            "acme.kit",
            &[per_project, contrib("x", SettingType::String)],
        );
        assert_eq!(
            descs.iter().map(|d| d.per_project).collect::<Vec<_>>(),
            [true, false]
        );
    }
}
