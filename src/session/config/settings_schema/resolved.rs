//! Settings resolution with provenance, for `aoe settings explain` and `GET /api/settings/resolved`.
//!
//! Core keys: the named profile's override, else the user value, else the schema default
//! (plugin `setting_defaults` are reported but never applied). Plugin keys: the stored
//! value, else the manifest default.

use serde::Serialize;
use serde_json::Value;

use super::{runtime_schema, section_plugin_id, FieldDescriptor};
use crate::session::ProfileConfig;

/// Where a resolved value came from.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingSource {
    Profile {
        profile: String,
    },
    User,
    /// Reported only; never applied to runtime config.
    PluginDefault {
        plugin: String,
    },
    ManifestDefault {
        plugin: String,
    },
    SchemaDefault,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub source: SettingSource,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResolvedSetting {
    /// `section.field` or `plugin:<id>.<key>`.
    pub key: String,
    pub value: Value,
    pub source: SettingSource,
    /// Highest precedence first.
    pub candidates: Vec<Candidate>,
}

/// The field is the last segment, since plugin sections may contain dots.
fn split_key(key: &str) -> Option<(&str, &str)> {
    key.rsplit_once('.')
}

/// `None` for an unknown key. An empty `profile` answers from the global config alone.
pub fn resolve(key: &str, profile: &str) -> Option<ResolvedSetting> {
    Layers::load(profile)?.resolve(key)
}

/// Every setting, as [`resolve`] answers it.
pub fn resolve_all(profile: &str) -> Vec<ResolvedSetting> {
    let Some(layers) = Layers::load(profile) else {
        return Vec::new();
    };
    layers
        .schema
        .iter()
        .filter_map(|d| layers.resolve(&format!("{}.{}", d.section, d.field)))
        .collect()
}

/// The configs a resolution reads, loaded once for any number of keys.
struct Layers<'a> {
    cfg: Value,
    default_cfg: Value,
    schema: Vec<FieldDescriptor>,
    profile: Option<ProfileLayer<'a>>,
}

struct ProfileLayer<'a> {
    name: &'a str,
    overrides: ProfileConfig,
    merged: Value,
}

impl<'a> Layers<'a> {
    fn load(profile: &'a str) -> Option<Self> {
        let global = crate::session::Config::load();
        if let Err(e) = &global {
            tracing::warn!(target: "session.store", "Failed to load global config, using defaults: {e}");
        }
        let global_loads = global.is_ok();
        let config = global.unwrap_or_default();
        let cfg = serde_json::to_value(&config).ok()?;
        // Sessions ignore any profile when the global config does not load, and one whose own
        // file does not.
        let profile = if profile.is_empty() || !global_loads {
            None
        } else {
            let overrides = crate::session::load_profile_config(profile).unwrap_or_else(|e| {
                tracing::warn!(target: "session.profile", "Ignoring the config of profile '{profile}': {e:#}");
                ProfileConfig::default()
            });
            let merged = crate::session::merge_configs(config, &overrides);
            Some(ProfileLayer {
                name: profile,
                merged: serde_json::to_value(merged).ok()?,
                overrides,
            })
        };
        Some(Self {
            cfg,
            default_cfg: serde_json::to_value(crate::session::Config::default()).ok()?,
            schema: runtime_schema(),
            profile,
        })
    }

    fn resolve(&self, key: &str) -> Option<ResolvedSetting> {
        let mut resolved = resolve_with(key, &self.cfg, &self.default_cfg, &self.schema)?;
        let (section, field) = split_key(key)?;
        let overridable = super::descriptor(section, field).is_some_and(|d| d.profile_overridable);
        let Some(layer) = self.profile.as_ref().filter(|_| overridable) else {
            return Some(resolved);
        };
        let own = layer.overrides.overrides.get(section);
        if let Some(own) = own.and_then(|s| s.get(field)) {
            // A saved config leaves out some values, such as an empty list.
            let value = layer.merged.get(section).and_then(|s| s.get(field));
            resolved.value = value.unwrap_or(own).clone();
            resolved.source = SettingSource::Profile {
                profile: layer.name.to_string(),
            };
            let source = resolved.source.clone();
            resolved.candidates.insert(
                0,
                Candidate {
                    source,
                    value: own.clone(),
                },
            );
        }
        Some(resolved)
    }
}

fn resolve_with(
    key: &str,
    cfg: &Value,
    default_cfg: &Value,
    schema: &[FieldDescriptor],
) -> Option<ResolvedSetting> {
    let (section, field) = split_key(key)?;
    if !schema
        .iter()
        .any(|d| d.section == section && d.field == field)
    {
        return None;
    }
    if let Some(plugin_id) = section_plugin_id(section) {
        Some(resolve_plugin_own(key, plugin_id, field, cfg))
    } else {
        Some(resolve_core(key, section, field, cfg, default_cfg))
    }
}

fn resolve_core(
    key: &str,
    section: &str,
    field: &str,
    cfg: &Value,
    default_cfg: &Value,
) -> ResolvedSetting {
    let schema_default = default_cfg
        .get(section)
        .and_then(|s| s.get(field))
        .cloned()
        .unwrap_or(Value::Null);
    let stored = cfg.get(section).and_then(|s| s.get(field)).cloned();

    let user = stored.filter(|v| *v != schema_default);

    let mut candidates = Vec::new();
    if let Some(v) = &user {
        candidates.push(Candidate {
            source: SettingSource::User,
            value: v.clone(),
        });
    }

    for p in crate::plugin::registry().active() {
        if let Some(tv) = p.manifest.setting_defaults.get(key) {
            if let Ok(v) = serde_json::to_value(tv) {
                candidates.push(Candidate {
                    source: SettingSource::PluginDefault {
                        plugin: p.id().to_string(),
                    },
                    value: v,
                });
            }
        }
    }

    candidates.push(Candidate {
        source: SettingSource::SchemaDefault,
        value: schema_default.clone(),
    });

    let (source, value) = match user {
        Some(v) => (SettingSource::User, v),
        None => (SettingSource::SchemaDefault, schema_default),
    };
    ResolvedSetting {
        key: key.to_string(),
        value,
        source,
        candidates,
    }
}

fn resolve_plugin_own(key: &str, plugin_id: &str, field: &str, cfg: &Value) -> ResolvedSetting {
    let mut candidates = Vec::new();

    if let Some(v) = super::plugin_storage_value(cfg, plugin_id, field) {
        candidates.push(Candidate {
            source: SettingSource::User,
            value: v.clone(),
        });
    }

    if let Some(p) = crate::plugin::registry().get(plugin_id) {
        if let Some(s) = p.manifest.settings.iter().find(|s| s.key == field) {
            if let Some(tv) = &s.default {
                if let Ok(v) = serde_json::to_value(tv) {
                    candidates.push(Candidate {
                        source: SettingSource::ManifestDefault {
                            plugin: plugin_id.to_string(),
                        },
                        value: v,
                    });
                }
            }
        }
    }

    if candidates.is_empty() {
        candidates.push(Candidate {
            source: SettingSource::ManifestDefault {
                plugin: plugin_id.to_string(),
            },
            value: Value::Null,
        });
    }

    finish(key, candidates)
}

fn finish(key: &str, candidates: Vec<Candidate>) -> ResolvedSetting {
    let winner = candidates.first().cloned().unwrap_or(Candidate {
        source: SettingSource::SchemaDefault,
        value: Value::Null,
    });
    ResolvedSetting {
        key: key.to_string(),
        value: winner.value,
        source: winner.source,
        candidates,
    }
}
