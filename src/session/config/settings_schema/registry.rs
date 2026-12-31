//! The assembled settings schema: every section's derived descriptors in one list.

use super::FieldDescriptor;
use crate::session::config::{
    AcpConfig, AuthConfig, DiffConfig, LoggingConfig, McpConfig, SandboxConfig, ServeConfig,
    SessionConfig, SkillsConfig, SpeechConfig, SystemdSettings, TelemetryConfig, ThemeConfig,
    TmuxConfig, UpdatesConfig, VoiceConfig, WebConfig, WorktreeConfig,
};
use crate::sound::SoundConfig;
use crate::status_hooks::StatusHookConfig;

/// All settings descriptors, in section then field order.
pub fn schema() -> Vec<FieldDescriptor> {
    schema_ref().to_vec()
}

/// [`schema`] without the clone, for callers that only read.
pub fn schema_ref() -> &'static [FieldDescriptor] {
    static SCHEMA: std::sync::OnceLock<Vec<FieldDescriptor>> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(build_schema)
}

fn build_schema() -> Vec<FieldDescriptor> {
    let mut out = Vec::new();
    out.extend(ThemeConfig::settings_descriptors());
    out.extend(UpdatesConfig::settings_descriptors());
    out.extend(TelemetryConfig::settings_descriptors());
    out.extend(WorktreeConfig::settings_descriptors());
    out.extend(SandboxConfig::settings_descriptors());
    out.extend(TmuxConfig::settings_descriptors());
    out.extend(SystemdSettings::settings_descriptors());
    out.extend(SessionConfig::settings_descriptors());
    out.extend(SoundConfig::settings_descriptors());
    out.extend(StatusHookConfig::settings_descriptors());
    out.extend(WebConfig::settings_descriptors());
    out.extend(McpConfig::settings_descriptors());
    out.extend(AuthConfig::settings_descriptors());
    out.extend(ServeConfig::settings_descriptors());
    out.extend(AcpConfig::settings_descriptors());
    out.extend(DiffConfig::settings_descriptors());
    out.extend(SkillsConfig::settings_descriptors());
    out.extend(SpeechConfig::settings_descriptors());
    out.extend(VoiceConfig::settings_descriptors());
    out.extend(LoggingConfig::settings_descriptors());
    out
}

/// The core [`schema`] plus a virtual `plugin:<id>` section per active plugin.
pub fn runtime_schema() -> Vec<FieldDescriptor> {
    let mut out = schema();
    for p in crate::plugin::registry().active() {
        out.extend(super::plugin::plugin_field_descriptors(
            p.id(),
            &p.manifest.settings,
        ));
    }
    out
}

pub fn descriptor(section: &str, field: &str) -> Option<&'static FieldDescriptor> {
    schema_ref()
        .iter()
        .find(|d| d.section == section && d.field == field)
}

/// A schema section describes every field, so an undescribed key in it is skipped or a typo.
pub fn section_in_schema(section: &str) -> bool {
    schema_ref().iter().any(|d| d.section == section)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::Config;

    #[test]
    fn select_defaults_and_options_deserialize() {
        use super::super::{merge_json, WidgetKind};
        let defaults = serde_json::to_value(Config::default()).unwrap();
        for desc in schema_ref() {
            let WidgetKind::Select { options } = &desc.widget else {
                continue;
            };
            let path = desc.path();
            let default = defaults
                .get(&desc.section)
                .and_then(|s| s.get(&desc.field))
                .or(desc.default.as_ref())
                .unwrap_or_else(|| panic!("{path} has no default"));
            assert!(
                options
                    .iter()
                    .any(|option| default.as_str() == Some(option.value.as_str())),
                "{path} default {default} is not a declared option"
            );
            for option in options {
                let mut candidate = defaults.clone();
                merge_json(
                    &mut candidate,
                    &serde_json::json!({
                        &desc.section: { &desc.field: &option.value }
                    }),
                );
                serde_json::from_value::<Config>(candidate)
                    .unwrap_or_else(|error| panic!("{path} option {:?}: {error}", option.value));
            }
        }
    }

    #[test]
    fn config_defaults_match_empty_toml_and_each_schema_table() {
        let defaults = serde_json::to_value(Config::default()).unwrap();
        let sections: std::collections::BTreeSet<_> = schema_ref()
            .iter()
            .map(|desc| desc.section.as_str())
            .collect();
        for input in std::iter::once(String::new())
            .chain(sections.into_iter().map(|section| format!("[{section}]\n")))
        {
            let parsed: Config =
                toml::from_str(&input).unwrap_or_else(|error| panic!("{input:?}: {error}"));
            assert_eq!(
                serde_json::to_value(parsed).unwrap(),
                defaults,
                "Config::default() differs from parsing {input:?}"
            );
        }
    }

    #[test]
    fn default_config_tables_have_schema_sections_or_explicit_exemptions() {
        let defaults = serde_json::to_value(Config::default()).unwrap();
        for (section, value) in defaults.as_object().unwrap() {
            if !value.is_object() || section_in_schema(section) {
                continue;
            }
            match section.as_str() {
                // Arbitrary commands stay outside the web settings schema.
                "hooks" | "host_hooks" => {}
                // Runtime bookkeeping is persisted separately in state.toml.
                "app_state" => {}
                _ => panic!("Config table {section} has no schema section or explicit exemption"),
            }
        }
    }

    #[test]
    fn schema_has_no_duplicate_paths() {
        let schema = schema();
        let mut seen = std::collections::HashSet::new();
        for d in &schema {
            assert!(seen.insert(d.path()), "duplicate field path {}", d.path());
        }
    }

    #[test]
    fn summaries_and_option_labels_are_plain_words() {
        use super::super::WidgetKind;
        let banned = ["AOE_", "config.toml", "Applies to every Profile"];
        let has_flag = |text: &str| {
            text.split_whitespace().any(|w| {
                let w = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
                w.strip_prefix("--")
                    .is_some_and(|f| f.starts_with(char::is_alphabetic))
            })
        };
        let mut bad = Vec::new();
        for d in schema_ref() {
            let summary = d.summary.as_deref().unwrap_or("");
            if has_flag(summary) || banned.iter().any(|b| summary.contains(b)) {
                bad.push(format!("{} summary: {summary}", d.path()));
            }
            if let WidgetKind::Select { options } = &d.widget {
                for o in options.iter().filter(|o| {
                    o.label == o.value.to_lowercase() && o.label.chars().any(char::is_alphabetic)
                }) {
                    bad.push(format!("{} option label `{}`", d.path(), o.label));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "plain-words violations:\n{}",
            bad.join("\n")
        );
    }

    #[test]
    fn number_units_and_zero_meanings() {
        use super::super::{NumberUnit as U, WidgetKind, ZeroMeaning as Z};
        let got: Vec<(String, U, Option<Z>, Option<i64>)> = schema_ref()
            .iter()
            .filter_map(|d| match &d.widget {
                WidgetKind::Number {
                    unit: Some(unit),
                    zero,
                    on_default,
                    ..
                } => Some((d.path(), *unit, *zero, *on_default)),
                _ => None,
            })
            .collect();
        let want = [
            (
                "theme.idle_decay_minutes",
                U::Minutes,
                Some(Z::Off),
                Some(5),
            ),
            ("systemd.tasks_max", U::Tasks, Some(Z::Default), Some(4096)),
            ("session.narrow_breakpoint", U::Columns, None, None),
            (
                "session.split_terminal_height_percent",
                U::Percent,
                None,
                None,
            ),
            (
                "session.split_terminal_min_width",
                U::Columns,
                Some(Z::Off),
                None,
            ),
            (
                "session.split_terminal_min_height",
                U::Rows,
                Some(Z::Off),
                None,
            ),
            ("session.snooze_duration_minutes", U::Minutes, None, None),
            (
                "session.session_id_poller_max_threads",
                U::Sessions,
                Some(Z::Default),
                Some(50),
            ),
            (
                "session.trash_retention_minutes",
                U::Minutes,
                Some(Z::Forever),
                None,
            ),
            (
                "session.auto_stop_idle_secs",
                U::Seconds,
                Some(Z::Off),
                Some(3600),
            ),
            (
                "session.prevent_sleep_idle_grace_minutes",
                U::Minutes,
                None,
                None,
            ),
            ("web.notify_wait_for_response_secs", U::Seconds, None, None),
            (
                "acp.replay_events",
                U::Events,
                Some(Z::Unlimited),
                Some(10000),
            ),
            ("acp.compaction_reminder_percent", U::Percent, None, None),
            ("acp.notice_timeout_secs", U::Seconds, None, None),
            (
                "acp.silent_orphan_grace_secs",
                U::Seconds,
                Some(Z::Off),
                None,
            ),
            ("acp.auto_stop_idle_secs", U::Seconds, Some(Z::Off), None),
            ("diff.context_lines", U::Lines, None, None),
            ("logging.max_size_mib", U::Mib, None, None),
            ("logging.keep_count", U::Files, None, None),
        ]
        .map(|(path, unit, zero, on)| (path.to_string(), unit, zero, on));
        assert_eq!(got, want);
        // Leaving 0 needs a nonzero value to fill in: `on_default`, or else the declared default.
        for d in schema_ref() {
            if let WidgetKind::Number {
                zero: Some(_),
                on_default,
                ..
            } = &d.widget
            {
                let fill = on_default.or_else(|| d.default.as_ref()?.as_i64());
                assert!(fill.is_some_and(|n| n > 0), "{} needs on_default", d.path());
            }
        }
    }

    #[test]
    fn acp_section_fields_are_all_structured_view_settings() {
        // The web tags every acp row "Structured view only" by section. A field
        // that also changes Terminal view belongs in another section, or the
        // web rule needs an exception.
        let fields: Vec<&str> = schema_ref()
            .iter()
            .filter(|d| d.section == "acp")
            .map(|d| d.field.as_str())
            .collect();
        assert_eq!(
            fields,
            [
                "structured_view",
                "structured_view_agents",
                "default_agent",
                "restrict_agents",
                "allowed_agents",
                "max_concurrent_workers",
                "replay_events",
                "node_path",
                "show_tool_durations",
                "wrap_tool_output",
                "show_message_times",
                "compaction_reminder",
                "compaction_reminder_percent",
                "notice_display",
                "notice_timeout_secs",
                "silent_orphan_grace_secs",
                "auto_stop_idle_secs",
                "rate_limit_auto_resume",
                "rate_limit_failover",
                "rate_limit_failover_accounts",
                "rate_limit_prefer_first_account",
                "allow_agent_install",
                "auto_install_adapters",
                "acp_defaults",
            ]
        );
    }

    #[test]
    fn field_declared_repo_and_write_policies() {
        use super::super::{RepoPolicy, ValidationKind, WebWritePolicy};
        for (field, validation) in [
            ("privileged", ValidationKind::None),
            ("required", ValidationKind::None),
            ("cap_add", ValidationKind::CapabilityList),
            ("cap_drop", ValidationKind::CapabilityList),
            ("security_opt", ValidationKind::SecurityOptList),
            ("extra_run_args", ValidationKind::None),
        ] {
            let d = descriptor("sandbox", field).unwrap_or_else(|| panic!("sandbox.{field}"));
            assert_eq!(d.repo_policy, RepoPolicy::Deny, "sandbox.{field}");
            assert_eq!(d.validation, validation, "sandbox.{field}");
            assert!(
                matches!(d.web_write, WebWritePolicy::LocalOnly { .. }),
                "sandbox.{field} must be local_only, got {:?}",
                d.web_write
            );
        }
    }

    #[test]
    fn field_repo_policy_resolves_from_field_then_section() {
        use super::super::RepoPolicy;
        for (section, field, expected) in [
            ("sandbox", "extra_volumes", RepoPolicy::Deny),
            ("sandbox", "selinux_relabel", RepoPolicy::Deny),
            ("sandbox", "shared_credential", RepoPolicy::Deny),
            ("worktree", "path_template", RepoPolicy::Deny),
            ("session", "default_tool", RepoPolicy::Deny),
            ("session", "agent_detect_as", RepoPolicy::Allow),
            // Inherited from the section's repo_default.
            ("session", "yolo_mode_default", RepoPolicy::Deny),
            ("sandbox", "memory_limit", RepoPolicy::Allow),
            ("sandbox", "container_runtime", RepoPolicy::Allow),
            ("worktree", "auto_cleanup", RepoPolicy::Allow),
        ] {
            let d = descriptor(section, field).unwrap_or_else(|| panic!("{section}.{field}"));
            assert_eq!(d.repo_policy, expected, "{section}.{field}");
        }

        assert!(
            !descriptor("sandbox", "container_runtime")
                .unwrap()
                .profile_overridable
        );
    }
}
