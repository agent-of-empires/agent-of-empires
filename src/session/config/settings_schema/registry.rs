//! The assembled settings schema: every section's derived descriptors in one list.

use super::FieldDescriptor;
use crate::session::config::{
    AcpConfig, AuthConfig, DiffConfig, LoggingConfig, McpConfig, SandboxConfig, ServeConfig,
    SessionConfig, SkillsConfig, SpeechConfig, SystemdSettings, TelemetryConfig, ThemeConfig,
    TmuxConfig, UpdatesConfig, WebConfig, WorktreeConfig,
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

    /// The derive defaults both policies to open, so a new setting lands here until
    /// it either declares a stricter `web` or `repo` policy or is added as open.
    #[test]
    fn web_and_repo_writable_settings_are_listed() {
        use super::super::WebWritePolicy;
        use crate::session::config::repo_config::repo_may_override_field;
        const WEB: &[(&str, &str)] = &[
            ("theme", "name web_name color_mode idle_decay_minutes"),
            ("updates", "update_check_mode auto_update_plugins"),
            ("telemetry", "enabled"),
            ("tmux", "status_bar mouse clipboard vt_live"),
            (
                "systemd",
                "enabled survive_daemon_restart slice memory_max tasks_max",
            ),
            (
                "session",
                "default_tool default_instructions yolo_mode_default show_diagnostics_pane
                show_terminal_row sidebar_position narrow_layout narrow_breakpoint
                split_terminal_height_percent split_terminal_min_width split_terminal_min_height
                agent_hooks merge_hooks_into_selected_agent smart_rename name_agent_session
                scratch_smart_rename smart_rename_agent conversation_summary auto_resume_on_restart
                opencode_preassign_session_id mouse_capture host_tab_title strict_hotkeys
                snooze_duration_minutes session_id_poller_max_threads delete_to_trash confirm_delete
                trash_retention_minutes auto_stop_idle_secs unused_sessions prevent_sleep_when_active
                prevent_sleep_idle_grace_minutes row_tag show_activity_age show_structured_badge
                hide_snoozed_with_stopped live_send_exit_chord live_send_leader confirm_before_quit
                unread_indicator show_tips show_shortcut_bar tie_workdir_to_name",
            ),
            (
                "sound",
                "enabled server_enabled browser_enabled server_volume browser_volume browser_scope
                server_start_enabled server_running_enabled server_waiting_enabled server_idle_enabled
                server_error_enabled browser_approval_enabled browser_waiting_enabled
                browser_idle_enabled browser_error_enabled",
            ),
            ("status_hooks", "enabled"),
            (
                "web",
                "notifications_enabled notify_on_waiting notify_on_idle notify_on_error
                notify_on_wake_fire notify_wait_for_response_secs notify_show_request_details
                notify_inline_actions notify_muted_plugins auto_open_diff_pane auto_open_terminal_pane
                auto_open_plugin_panes show_sidebar_counts mobile_key_bar",
            ),
            ("mcp", "enabled"),
            ("auth", "persist_sessions"),
            ("serve", "port funnel_port"),
            (
                "acp",
                "structured_view structured_view_agents default_agent max_concurrent_workers
                replay_events show_tool_durations wrap_tool_output show_message_times
                compaction_reminder compaction_reminder_percent notice_display notice_timeout_secs
                silent_orphan_grace_secs auto_stop_idle_secs rate_limit_auto_resume acp_defaults",
            ),
            ("diff", "default_branch context_lines split_view"),
            ("speech", "suggest_words"),
            (
                "logging",
                "default_level targets output file_path rotation max_size_mib keep_count show_spans",
            ),
        ];
        // Effective repo access also requires an eligible section and a profile-overridable field.
        const REPO: &[(&str, &str)] = &[
            ("updates", "update_check_mode"),
            (
                "worktree",
                "auto_cleanup delete_branch_on_cleanup init_submodules default_base_branch",
            ),
            (
                "sandbox",
                "auto_cleanup cpu_limit memory_limit port_mappings network default_terminal_mode
                volume_ignores volume_ignores_strategy custom_instruction",
            ),
            ("session", "agent_detect_as"),
        ];
        let listed = |table: &[(&str, &str)]| -> std::collections::BTreeSet<String> {
            table
                .iter()
                .flat_map(|(section, fields)| {
                    fields
                        .split_whitespace()
                        .map(move |field| format!("{section}.{field}"))
                })
                .collect()
        };
        let open = |is_open: &dyn Fn(&FieldDescriptor) -> bool| {
            schema_ref()
                .iter()
                .filter(|d| is_open(d))
                .map(|d| format!("{}.{}", d.section, d.field))
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(open(&|d| d.web_write == WebWritePolicy::Allow), listed(WEB));
        assert_eq!(
            open(&|d| repo_may_override_field(&d.section, &d.field)),
            listed(REPO)
        );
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
