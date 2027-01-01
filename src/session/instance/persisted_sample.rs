//! Fully populated `sessions.json` row for the persisted-shape snapshot. Add every new
//! `Option`, collection or skipped-when-default field here.

use super::Instance;
use crate::session::test_support::round_trip_sample;
use serde_json::{json, Value};

pub(crate) fn instance() -> Value {
    let when = "2026-01-02T03:04:05Z";
    let binding = json!({
        "agent": "claude",
        "stores": ["/store"],
        "configuration": [{"filesystem": "host", "path": "/cfg"}],
        "cwd": "/work",
        "cwd_filesystem": "host",
        "filesystem": "host",
        "exported_default_store": true,
    });
    let conversation = json!({
        "session_id": "sid",
        "execution": binding,
        "provenance": "observed",
        "transcript_path": "/t.jsonl",
    });
    let omp = json!({
        "layout": {
            "sessions": "/s",
            "managed_sessions": "/m",
            "terminal_sessions": "/t",
            "kind": "managed",
        },
        "launched_at_ms": 5_000_000_000_u64,
        "launch_id": "l",
        "launch_marker": "m",
        "routing_fingerprint": "f",
        "container_runtime": "docker",
    });
    let container = json!({
        "runtime": crate::containers::persisted_sample(),
        "name": "aoe-c",
        "id": "cid",
        "mounts": [{"host_path": "/h", "container_path": "/c", "read_only": true}],
        "shadow_mounts": ["/shadow"],
    });
    let active = json!({
        "launch_id": "l",
        "binding": binding,
        "capture": {"Omp": omp},
        "container": container,
        "container_cwd": "/workspace",
        "capture_plugin": "p",
    });
    let state = json!({
        "tool": "claude",
        "session_id": "sid",
        "binding": conversation,
        "intent": {"kind": "Use", "value": "sid"},
        "resume_binding": conversation,
        "active": active,
        "pi_session_path": "/pi",
        "minted_launch": {"session_id": "sid", "launch_id": "l", "confirmed": true},
    });
    let scopes = json!([{"state": "owned", "unit": "u"}, {"state": "unscoped"}]);
    let prime = json!({"state": "owned", "runtime": crate::process::prime::persisted_sample()});
    let pane = json!({"session_id": "$1", "pane_id": "%1", "pane_pid": 123});
    let birth = json!({"boot_id": "boot", "start_id": "start"});
    let server = json!({"socket": "/tmux", "pid": 42, "birth": birth});

    let terminal_handoff = json!({
        "id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
        "profile": "default",
        "profile_identity": [5_000_000_000_u64, 5_000_000_001_u64],
        "generation": 5_000_000_000_u64,
        "target_generation": 5_000_000_000_u64,
        "stage": "retirement_pending",
        "context": {"mode": "keep", "native_store": binding},
        "source_acp_session_id": "acp",
        "source_event_seq": 5_000_000_000_u64,
        "final_event_seq": 5_000_000_000_u64,
        "source_conversation": state,
        "runner": {
            "state": "captured",
            "pid": 4_000_000_000_u32,
            "generation": 5_000_000_000_u64,
            "birth_fingerprint": {"boot": vec![0u8; 32], "process": vec![0u8; 32]},
            "prime": prime,
            "scopes": scopes,
        },
        "unborn_fence": {
            "producer_epoch": 5_000_000_000_u64,
            "producer_id": "67e55044-10b1-426f-9247-bb680e5fe0c8",
            "source_generation": 5_000_000_000_u64,
            "fence_generation": 2,
        },
        "terminal": state,
        "outcome": "continue",
        "preserve_native_history": false,
        "launch_required": true,
        "launch_started": true,
        "launch": {
            "generation": 5_000_000_000_u64,
            "prior": state,
            "launched": state,
            "capture_started_at": {"secs_since_epoch": 5_000_000_000_u64, "nanos_since_epoch": 0},
            "omp_capture_metadata": omp,
            "confirm_desired_conversation": true,
            "launch_declaration": {"plugin": "agent-of-empires.claude", "command": "claude"},
            "receipt": {"identity": pane, "server": server},
            "birth_inventory": {
                "socket": "/tmux",
                "server": server,
                "panes": [{"identity": pane, "birth": birth}],
            },
        },
        "selector_ended": true,
    });

    let mut row = json!({
        "id": "abcd1234",
        "title": "title",
        "mcp_toggles": {"docs": false},
        "terminal_scopes": scopes,
        "last_auto_title": "auto",
        "first_launch_names_agent": true,
        "smart_rename_attempted": true,
        "project_path": "/project",
        "group_path": "g",
        "parent_session_id": "parent",
        "command": "claude",
        "extra_args": "--x",
        "tool": "claude",
        "detect_as": "claude",
        "yolo_mode": true,
        "status": "running",
        "created_at": when,
        "last_accessed_at": when,
        "idle_entered_at": when,
        "last_idle_at": when,
        "launch_executable": "/bin/claude",
        "archived_at": when,
        "ignored_at": when,
        "snoozed_until": when,
        "unread": true,
        "idle_dormant_since": when,
        "pinned_at": when,
        "trashed_at": when,
        "trash_lifecycle_id": "trash",
        "failed_purge": {
            "lifecycle_generation": 5_000_000_000_u64,
            "trashed_at": when,
            "trash_lifecycle_id": "trash",
            "forced": true,
        },
        "pre_trash_project_path": "/before",
        "lifecycle_reservation": {"op": "launch", "generation": 5_000_000_000_u64, "at": when},
        "terminal_handoff": terminal_handoff,
        "plugin_meta": {"aoe.web": {"key": "value"}},
        "created_by_plugin": "aoe.web",
        "plugin_create_idempotency": {"key": "k", "payload_hash": "h"},
        "suggestion": {"provider_id": "p", "id": "i", "profile": "default", "source_url": "https://github.com/o/r/pull/42"},
    });
    row["launched_startup_turns"] = json!({"command": ["a"], "extra_args": ["b"]});
    let sandbox_info = json!({
        "enabled": true,
        "container_id": "cid",
        "image": "ubuntu",
        "container_name": "aoe-c",
        "extra_env": ["A=1"],
        "custom_instruction": "careful",
        "container_workdir": "/w",
        "before_start_hook_env": ["B"],
        "provider": "docker",
    });
    let rest = json!({
        "created_from": "dashboard",
        "unused_reset_at": when,
        "account_pinned": true,
        "pending_initial_turn": {
            "text": "go",
            "attachments": [{
                "id": "a", "kind": "image", "mime_type": "image/png", "name": "n.png", "size": 5_000_000_000_u64,
            }],
            "synthesized": true,
            "error": "e",
            "error_code": "c",
            "id": "turn",
            "origin": "tui",
            "origin_session": "s",
        },
        "queued_prompts": [{
            "id": "q",
            "seq": 5_000_000_000_u64,
            "text": "t",
            "attachments": [{"id": "a", "kind": "audio", "mime_type": "audio/wav", "size": 5_000_000_000_u64}],
            "created_at": when,
            "origin_device": "d",
            "origin_plugin": "p",
            "origin_session": "s",
            "origin": "cli",
        }],
        "queued_prompt_next_seq": 5_000_000_000_u64,
        "prompt_receipts": { "prompt-id": "delivered" },
        "scheduled_prompts": [{
            "id": "later", "text": "check", "due_at": when, "delivery_started": true,
            "delivery_attempt": "00000000-0000-4000-8000-000000000001",
        }],
        "acp_mode_id": "plan",
        "scratch": true,
        "created_without_setup": true,
        "default_instructions_sent": true,
        "worktree_info": {
            "branch": "b",
            "main_repo_path": "/repo",
            "managed_by_aoe": true,
            "created_at": when,
            "base_branch": "main",
        },
        "workspace_info": {
            "branch": "b",
            "workspace_dir": "/ws",
            "repos": [{
                "name": "r",
                "source_path": "/src",
                "branch": "b",
                "worktree_path": "/wt",
                "main_repo_path": "/repo",
                "managed_by_aoe": true,
                "branch_preexisting": true,
                "base_branch": "main",
                "base_branch_override": "dev",
                "diff_base_generation": 5_000_000_000_u64,
            }],
            "created_at": when,
            "cleanup_on_delete": false,
        },
        "sandbox_info": sandbox_info,
        "sandbox_pin": {"runtime": crate::containers::persisted_sample(), "container_id": "cid"},
        "unsaved_container": "s",
        "sandbox_store_generation": 200_u8,
        "sandbox_store_transition_paths": [{"source": "/a", "destination": "/b"}],
        "sandbox_content_policy": 200_u8,
        "sandbox_content_resets": [{
            "slot": "s",
            "transaction": "t",
            "tool": "claude",
            "agent": "claude",
            "roots": ["/r"],
            "recovery": ["/rec"],
            "terminal": {"pending": true, "generation": 5_000_000_000_u64},
            "structured": {"pending": true, "generation": 5_000_000_000_u64},
            "retired_terminal": "sid",
            "retired_terminal_binding": conversation,
            "retired_structured": ["sid"],
            "retired_import": true,
        }],
    });
    let rest2 = json!({
        "hidden_at": when,
        "terminal_info": {"created": true},
        "agent_session_id": "sid",
        "agent_session_binding": conversation,
        "resume_binding": conversation,
        "active_execution": active,
        "sandbox_launch": {"launch_id": "l", "container": container},
        "launch_declaration": {"plugin": "agent-of-empires.claude", "command": "claude"},
        "minted_launch": {"session_id": "sid", "launch_id": "l", "confirmed": true},
        "unwritten_pin": {"session_id": "sid", "launch_id": "l"},
        "host_terminal_takeover_owner": "agent-of-empires.prime-agent",
        "omp_capture_generation": "g",
        "lifecycle_generation": 5_000_000_000_u64,
        "unproven_native_birth_generation": 5_000_000_000_u64,
        "native_birth_checkpoint": {
            "generation": 5_000_000_000_u64,
            "session_name": "agent",
            "receipt": {"identity": pane, "server": server},
            "prior": state,
            "launched": state,
            "capture_started_at": {"secs_since_epoch": 5_000_000_000_u64, "nanos_since_epoch": 0},
            "launch_executable": "/bin/claude",
            "launch_declaration": {"plugin": "agent-of-empires.claude", "command": "claude"},
            "omp_capture_metadata": omp,
        },
        "prior_tool_session_ids": {"claude": {
            "agent_session_id": "sid",
            "agent_session_binding": conversation,
            "pi_session_path": "/pi",
            "acp_session_id": "acp",
        }},
        "resume_probe_failed_sid": "sid",
        "resume_intent": {"kind": "Fork", "value": {"from": "sid"}},
    });
    let switch_choice = json!({
        "choice": state,
        "acp_session_id": "acp",
        "fork_pending": "parent",
        "import_pending": true,
        "project_path": "/work",
        "agent_name": "claude",
        "agent_provider": "vertex",
        "authority": {"id": "00000000-0000-4000-8000-000000000001", "phase": "pending"},
        "sandboxed": true,
    });
    let switch_runtime = crate::containers::persisted_sample();
    let switch_proof = json!({"Docker": {"id": "engine"}});
    let switch_guest = json!({
        "name": "aoe-c", "id": "a".repeat(64), "switch_label": "s",
        "engine": switch_proof, "apple_route": null, "incarnation": null,
    });
    row.as_object_mut().unwrap().insert("staged_sandbox_switch".into(), json!({
        "attempt": {
            "id": "00000000-0000-4000-8000-000000000001",
            "profile": "default", "session_id": "s", "created_at": when,
            "source_context": vec![0_u8; 32], "context": vec![0_u8; 32],
            "generation": 5_000_000_000_u64,
            "preimage": switch_choice, "destination": switch_choice,
            "target": {"operation": "load", "session_id": "acp", "import": false},
            "origin": {"kind": "selection"},
            "producer": "00000000-0000-4000-8000-000000000002",
            "switch_source": {
                "binding": switch_choice, "model": "opus", "mode": "mode", "effort": "high",
                "load_capable": true, "terminal_rebind_pending": false,
                "destination": {"model": "opus", "mode": "mode", "terminal_rebind_pending": false},
            },
        },
        "label": "s",
        "runtime": {"snapshot": switch_runtime, "proof": switch_proof},
        "prior_pin": {"runtime": switch_runtime, "container_id": "cid"},
        "predecessor": switch_guest,
        "target": {
            "guest": switch_guest, "info": sandbox_info,
            "pin": {"runtime": switch_runtime, "container_id": "cid"},
            "launch": {"owner": {
                "pid": 42, "generation": 5_000_000_000_u64,
                "birth_fingerprint": {"boot": vec![0_u8; 32], "process": vec![0_u8; 32]},
            }, "store": binding, "scope": {"state": "unscoped"}, "prime": {"state": "not_prime"}},
        },
        "provider_switch_id": "00000000-0000-4000-8000-000000000003",
        "phase": "staged",
    }));
    let rest3 = json!({
        "mcp_links": ["peer"],
        "notify_on_waiting": true,
        "notify_on_idle": true,
        "notify_on_error": true,
        "callback_url": "https://example.com/hook",
        "idempotency_key": "key",
        "base_branch_override": "dev",
        "diff_base_generation": 5_000_000_000_u64,
        "runtime": "structured",
        "agent_name": "claude",
        "agent_model": "opus",
        "agent_provider": "anthropic",
        "acp_effort": "high",
        "acp_model_config": {"k": "v"},
        "acp_establishment": {"state": "applied", "attempt_id": "00000000-0000-4000-8000-000000000001"},
        "acp_session_id": "acp",
        "import_pending": true,
        "fork_pending": "parent",
        "fork_source_store": "/store",
        "terminal_rebind_pending": true,
        "capture_started_at": {"secs_since_epoch": 5_000_000_000_u64, "nanos_since_epoch": 0},
        "pi_session_path": "/pi",
        "retroactive_capture_excludes": [conversation],
    });
    for part in [rest, rest2, rest3] {
        row.as_object_mut()
            .unwrap()
            .extend(part.as_object().unwrap().clone());
    }
    row.as_object_mut().unwrap().insert(
        "pending_attach_move".to_owned(),
        json!({
            "from": "/work/primary",
            "to": "/workspace/primary",
            "primary": {"dev": 1, "ino": 2},
            "source_parent": {"dev": 1, "ino": 3},
            "workspace": {"dev": 1, "ino": 4},
            "main_repo": "/repo",
            "repair": {
                "admin": "/repo/.git/worktrees/primary",
                "admin_identity": {"dev": 1, "ino": 5},
                "gitfile": [1],
                "backlink": [2],
                "relative": false,
                "submodules": [{
                    "checkout": {"relative": [1], "gitdir": [2]},
                    "worktree_identity": {"dev": 1, "ino": 6},
                    "admin_identity": {"dev": 1, "ino": 7},
                    "gitfile": [3]
                }]
            }
        }),
    );
    round_trip_sample::<Instance>(row)
}
