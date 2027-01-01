//! Settings resolution with provenance, for `aoe settings explain` and `GET /api/settings/resolved`.
//!
//! Core keys: runtime constraints, the named profile's override, the user value, then the
//! schema default (plugin `setting_defaults` are reported but never applied). Plugin keys:
//! the stored value, else the manifest default. Machine-only reads omit runtime constraints.

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

use super::{runtime_schema, section_plugin_id, FieldDescriptor};
use crate::session::ProfileConfig;

/// Where a resolved value came from.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingSource {
    Runtime {
        policy: String,
    },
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
pub fn resolve(key: &str, profile: &str) -> Result<Option<ResolvedSetting>> {
    let layers = Layers::load(profile)?;
    let Some((section, field)) = split_key(key) else {
        return Ok(None);
    };
    let Some(d) = layers
        .schema
        .iter()
        .find(|d| d.section == section && d.field == field)
    else {
        return Ok(None);
    };
    let normalized = layers.normalize(std::iter::once(d))?;
    Ok(Some(layers.resolve(d, normalized.as_ref())))
}

/// Every setting, as [`resolve`] answers it.
pub fn resolve_all(profile: &str) -> Result<Vec<ResolvedSetting>> {
    let layers = Layers::load(profile)?;
    let normalized = layers.normalize(layers.schema.iter())?;
    Ok(layers
        .schema
        .iter()
        .map(|d| layers.resolve(d, normalized.as_ref()))
        .collect())
}

/// The configs a resolution reads, loaded once for any number of keys.
struct Layers<'a> {
    cfg: Value,
    default_cfg: Value,
    schema: Vec<FieldDescriptor>,
    profile: Option<ProfileLayer<'a>>,
    runtime: std::collections::HashMap<&'static str, Value>,
}

struct ProfileLayer<'a> {
    name: &'a str,
    overrides: ProfileConfig,
}

impl<'a> Layers<'a> {
    fn load(profile: &'a str) -> Result<Self> {
        let global = crate::session::Config::load();
        if let Err(e) = &global {
            tracing::warn!(target: "session.store", "Failed to load global config, using defaults: {e}");
        }
        let global_loads = global.is_ok();
        let config = global.unwrap_or_default();
        let cfg = serde_json::to_value(&config)?;
        let mut defaults = crate::session::Config::default();
        let default_cfg = serde_json::to_value(&defaults)?;
        let mut runtime = std::collections::HashMap::new();
        if !profile.is_empty() {
            crate::session::config::profile_config::apply_cityhall_overrides_with(
                &mut defaults,
                |key, value| {
                    runtime.insert(key, value);
                },
            );
        }
        // Sessions ignore any profile when the global config does not load, and one whose own
        // file does not.
        let profile = if profile.is_empty() || !global_loads {
            None
        } else {
            let overrides = crate::session::load_profile_config(profile).unwrap_or_else(|e| {
                tracing::warn!(target: "session.profile", profile, error = %e, "Ignoring the profile config");
                ProfileConfig::default()
            });
            Some(ProfileLayer {
                name: profile,
                overrides,
            })
        };
        Ok(Self {
            cfg,
            default_cfg,
            schema: runtime_schema(),
            profile,
            runtime,
        })
    }

    // Normalize only requested override-bearing fields. An unrelated global field can contain
    // a non-finite TOML float, whose JSON null cannot deserialize back into its numeric type.
    fn normalize<'d>(
        &self,
        requested: impl Iterator<Item = &'d FieldDescriptor>,
    ) -> Result<Option<Value>> {
        let Some(layer) = &self.profile else {
            return Ok(None);
        };
        let mut scaffold = None;
        for d in requested.filter(|d| d.profile_overridable) {
            let Some(own) = layer
                .overrides
                .overrides
                .get(&d.section)
                .and_then(|s| s.get(&d.field))
            else {
                continue;
            };
            let mut field = self
                .cfg
                .get(&d.section)
                .and_then(|s| s.get(&d.field))
                .cloned()
                .unwrap_or(Value::Null);
            super::merge_json(&mut field, own);
            let scaffold = scaffold.get_or_insert_with(|| self.default_cfg.clone());
            scaffold[&d.section][&d.field] = field;
        }
        scaffold
            .map(|scaffold| {
                let normalized: crate::session::Config = serde_json::from_value(scaffold)
                    .context("Failed to resolve profile settings")?;
                serde_json::to_value(normalized)
                    .context("Failed to serialize resolved profile settings")
            })
            .transpose()
    }

    fn resolve(&self, d: &FieldDescriptor, normalized: Option<&Value>) -> ResolvedSetting {
        let (section, field) = (d.section.as_str(), d.field.as_str());
        let key = format!("{section}.{field}");
        let mut resolved = if let Some(plugin_id) = section_plugin_id(section) {
            resolve_plugin_own(&key, plugin_id, field, &self.cfg)
        } else {
            resolve_core(&key, section, field, &self.cfg, &self.default_cfg)
        };
        if let Some(layer) = self.profile.as_ref().filter(|_| d.profile_overridable) {
            if let Some(own) = layer
                .overrides
                .overrides
                .get(section)
                .and_then(|s| s.get(field))
            {
                // A successfully normalized config leaves out some values, such as an empty list.
                let value = normalized
                    .and_then(|n| n.get(section))
                    .and_then(|s| s.get(field));
                resolved.value = value.unwrap_or(own).clone();
                resolved.source = SettingSource::Profile {
                    profile: layer.name.to_string(),
                };
                resolved.candidates.insert(
                    0,
                    Candidate {
                        source: resolved.source.clone(),
                        value: own.clone(),
                    },
                );
            }
        }
        if let Some(value) = self.runtime.get(key.as_str()) {
            resolved.value = value.clone();
            resolved.source = SettingSource::Runtime {
                policy: "cityhall".into(),
            };
            resolved.candidates.insert(
                0,
                Candidate {
                    source: resolved.source.clone(),
                    value: value.clone(),
                },
            );
        }
        resolved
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        config, create_profile,
        test_support::{isolate_app_dir, EnvGuard, LogCapture},
    };
    use serde_json::json;

    #[test]
    #[serial_test::serial]
    fn profile_provenance_does_not_merge_unrelated_nonfinite_values() {
        let _home = isolate_app_dir();
        let _mode = EnvGuard::unset(&["AOE_CITYHALL_MODE"]);
        create_profile("work").unwrap();
        std::fs::write(config::config_path().unwrap(), "sound.server_volume = nan\nworktree.enabled = true\nacp.acp_defaults.claude.pin_model = true\n").unwrap();
        let path = config::profile_config::get_profile_config_path("work").unwrap();
        for (own, enabled, defaults) in [
            ("", true, json!({"claude": {"pin_model": true}})),
            (
                "worktree.enabled = false\nacp.acp_defaults.claude.pin_model = false\n",
                false,
                json!({"claude": {}}),
            ),
        ] {
            std::fs::write(&path, own).unwrap();
            let all = resolve_all("work").unwrap();
            for (key, expected) in [
                ("worktree.enabled", json!(enabled)),
                ("acp.acp_defaults", defaults),
            ] {
                assert_eq!(resolve(key, "work").unwrap().unwrap().value, expected);
                assert_eq!(all.iter().find(|s| s.key == key).unwrap().value, expected);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn parse_failures_keep_runtime_provenance_without_logging_contents() {
        let _home = isolate_app_dir();
        let _mode = EnvGuard::set(&[("AOE_CITYHALL_MODE", "1")]);
        create_profile("work").unwrap();
        let profile = config::profile_config::get_profile_config_path("work").unwrap();
        for path in [profile, config::config_path().unwrap()] {
            std::fs::write(path, "environment = ['do-not-log-this-secret'\n").unwrap();
            let logs = LogCapture::start();
            let all = resolve_all("work").unwrap();
            let setting = all.iter().find(|s| s.key == "worktree.enabled").unwrap();
            assert_eq!(setting.value, json!(true));
            assert_eq!(
                setting.source,
                SettingSource::Runtime {
                    policy: "cityhall".into()
                }
            );
            let captured = logs.contents();
            assert!(captured.contains("Unable to load"), "{captured}");
            assert!(!captured.contains("do-not-log-this-secret"), "{captured}");
        }
    }
}
