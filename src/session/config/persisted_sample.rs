//! Fully populated `config.toml` and `state.toml` samples for the persisted-shape snapshot.
//! Add every new `Option`, collection or skipped-when-default field here.

use super::{AppStateConfig, Config};
use crate::session::test_support::round_trip_sample;
use serde_json::{json, Value};

pub(crate) fn config() -> Value {
    round_trip_sample::<Config>(json!({
        "agents": {"claude": {
            "status_map": {"Stop": "idle"},
            "status_rules": [{"status": "waiting", "contains": "approve?", "regex": "y/n"}],
        }},
        "environment": ["KEY=value"],
        "mcp": {"toggles": {"docs": false}, "tool_toggles": {"all": {"write": false}, "servers": {"docs": {"read": true, "tools": {"t": false}}}}},
        "tools": {"lazygit": {"command": "lazygit", "hotkey": "g", "background": true}},
        "keybinds": {"quit": ["q"]},
        "plugins": {"aoe.web": {
            "enabled": true,
            "source": "github:org/repo",
            "settings": {"key": "value"},
            "grant": {
                "manifest_hash": "abc",
                "capabilities": ["sessions"],
                "run_files": {"bin/worker": "sha256:abc"},
                "env_policy": "sha256:example-env",
                "takeover_policy": "sha256:example-takeover",
                "granted_at": "2026-01-02T03:04:05Z",
            },
            "dismissed_update": "1.2.3",
            "dev": true,
        }},
        "logging": {"targets": {"aoe": "debug"}},
        "acp": {
            "default_agent": "claude",
            "allowed_agents": ["claude"],
            "rate_limit_failover_accounts": ["work"],
            "acp_defaults": {"claude": {
                "model": "opus",
                "pin_model": true,
                "effort": "high",
                "mode": "plan",
                "effort_by_model": {"opus": "high"},
            }},
        },
        "session": {
            "default_tool": "claude",
            "default_instructions": "be terse",
            "agent_extra_args": {"claude": "--verbose"},
            "agent_command_override": {"claude": "claude-dev"},
            "smart_rename_model": {"claude": "haiku"},
            "custom_agents": {"mine": "mine --run"},
            "agent_detect_as": {"mine": "claude"},
            "agent_execution_as": {"mine": "claude"},
            "agent_acp_cmd": {"mine": "mine acp"},
            "agent_clear_alias": {"mine": "/clear"},
            "agent_config_dir": {"mine": "~/.mine"},
            "preview_link_prefixes": ["https://example.com/"],
        },
        "diff": {"default_branch": "main"},
        "serve": {
            "enabled": true,
            "bootstrap": {
                "host": "127.0.0.1",
                "auth": "token",
                "require_passphrase": true,
                "behind_proxy": false,
                "tailnet": false,
                "read_only": false,
                "cityhall": false,
                "allowed_host": ["example.com"],
                "allowed_origin": ["https://example.com"],
            },
            "tunnel_opt_in": true,
            "tunnel_name": "tunnel",
            "tunnel_url": "https://example.com",
        },
        "worktree": {"default_base_branch": "main"},
        "sandbox": {
            "default_image": "ubuntu",
            "extra_volumes": ["/a:/b"],
            "environment": ["A=1"],
            "cpu_limit": "2",
            "memory_limit": "4g",
            "port_mappings": ["8080:80"],
            "network": "bridge",
            "volume_ignores": ["target"],
            "cap_add": ["NET_ADMIN"],
            "cap_drop": ["MKNOD"],
            "security_opt": ["no-new-privileges"],
            "extra_run_args": ["--init"],
            "custom_instruction": "be careful",
        },
        "tmux": {"socket_name": "aoe"},
        "systemd": {"memory_max": "1G"},
        "web": {
            "notify_muted_plugins": ["acme.desks"],
            "server_name": "Studio",
            "servers": ["Mac mini=https://mini.example.com"],
        },
        "hooks": {"on_create": ["make"], "on_launch": ["make"], "on_destroy": ["make"]},
        "host_hooks": {"before_start": ["a"], "before_session": ["b"], "before_destroy": ["c"]},
        "sound": {"server_volume": 0.5, "browser_volume": 0.5, "browser_scope": "hidden_tab"},
        "status_hooks": {
            "on_starting": "a", "on_running": "b", "on_waiting": "c",
            "on_idle": "d", "on_error": "e", "on_change": "f",
        },
    }))
}

pub(crate) fn app_state() -> Value {
    round_trip_sample::<AppStateConfig>(json!({
        "last_seen_version": "1.2.3",
        "dismissed_update_version": "1.2.4",
        "dismissed_image_digest": "sha256:abc",
        "home_list_width": 40_000_u16,
        "home_list_height": 50_000_u16,
        "home_sidebar_collapsed": true,
        "diff_file_list_width": 60_000_u16,
        "show_preview_info": true,
        "home_split_terminal": true,
        "sort_order": "newest",
        "group_by": "group",
        "sidebar_view_changed_by": "tui",
        "last_browse_dir": "/tmp",
        "archived_section_collapsed": true,
        "hidden_section_collapsed": true,
        "project_group_collapsed": ["p"],
        "tips_seen": ["t"],
        "new_session_more_options": true,
        "projects_more_options": true,
        "new_session_last_tool": "t",
        "new_session_last_path": "/tmp/p",
        "setup_project_path": "/p",
        "web_ui_state": {"k": "v"},
        "setting_notices": [{"key": "session.default_attach_mode", "from": "tmux", "to": "live_send", "version": "1.28.0"}],
    }))
}
