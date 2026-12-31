//! The axum router and the request span every handler is traced under.

use axum::Router;
use std::sync::Arc;
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tracing::Instrument;

use super::access::{access_policy, cityhall_gate, security_headers};
#[cfg(feature = "web")]
use super::assets::{serve_asset, serve_index, serve_public_file};
use super::state::AppState;
use crate::server::{
    acp_ws, api, auth, device_code, live_ws, login, passkeys, push, runtime_ws, session_status_ws,
};

pub(super) fn build_router(state: Arc<AppState>) -> Router {
    use axum::routing::{delete, get, patch, post, put};
    let read_only = axum::middleware::from_fn_with_state(state.clone(), api::read_only_gate);

    let app = Router::new()
        .route("/api/runtime", get(super::runtime::get_runtime_info))
        .route(
            "/api/runtime/snapshot",
            get(super::runtime::get_runtime_snapshot),
        )
        .route(
            "/api/runtime/set-base-selection",
            get(api::select_session_diff_base),
        )
        .route("/api/runtime/ws", get(super::runtime::runtime_ws))
        // Explicit browser visibility heartbeat. Ordinary API requests do not
        // imply the dashboard is foregrounded, so they must not suppress push.
        .route("/api/presence", post(api::post_dashboard_presence))
        // Sessions
        .route(
            "/api/sessions",
            get(api::list_sessions)
                .post(api::create_session)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/creation-trust",
            post(api::review_creation_trust).layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/creation", get(api::creation_outcome))
        .route(
            "/api/sessions/{id}/creation/cancel",
            post(api::cancel_creation).layer(read_only.clone()),
        )
        // Static segment; registered before /api/sessions/{id} so the
        // literal "search" never resolves as a session id. See #2515.
        .route("/api/sessions/search", get(api::search_sessions))
        .route(
            "/api/sessions/create-progress/{key}",
            get(api::create_session_progress),
        )
        .route("/api/recent-projects", get(api::get_recent_projects))
        .route(
            "/api/workspace-ordering",
            put(api::update_workspace_ordering).layer(read_only.clone()),
        )
        .route(
            "/api/sidebar-view",
            patch(api::update_sidebar_view).layer(read_only.clone()),
        )
        // Atomic multi-session workspace delete.
        .route(
            "/api/workspaces",
            delete(api::delete_workspace).layer(read_only.clone()),
        )
        // Unified MCP management surface (#1996)
        .route(
            "/api/mcp/servers",
            get(api::get_mcp_servers).post(api::create_mcp_server),
        )
        .route(
            "/api/mcp/servers/{name}",
            put(api::edit_mcp_server).delete(api::delete_mcp_server),
        )
        .route(
            "/api/mcp/servers/{name}/resolve",
            post(api::resolve_mcp_conflict).layer(read_only.clone()),
        )
        .route(
            "/api/mcp/servers/{name}/keep",
            post(api::keep_mcp_server).layer(read_only.clone()),
        )
        .route(
            "/api/mcp/servers/{name}/drop",
            post(api::drop_mcp_server).layer(read_only.clone()),
        )
        .route("/api/mcp/toggles", get(api::get_mcp_toggles))
        .route(
            "/api/mcp/toggles/{layer}",
            put(api::put_mcp_toggle).layer(read_only.clone()),
        )
        .route("/api/mcp/auth", get(api::list_mcp_logins))
        .route(
            "/api/mcp/auth/start",
            post(api::start_mcp_login).layer(read_only.clone()),
        )
        .route(
            "/api/mcp/auth/complete",
            post(api::complete_mcp_login).layer(read_only.clone()),
        )
        .route("/api/mcp/auth/callback", get(api::mcp_login_callback))
        .route(
            "/api/mcp/auth/attempts/{attempt_id}",
            get(api::mcp_login_attempt)
                .delete(api::cancel_mcp_login_attempt)
                .layer(read_only.clone()),
        )
        .route(
            "/api/mcp/auth/{id}",
            delete(api::delete_mcp_login).layer(read_only.clone()),
        )
        // Unified skills management surface (#3050).
        .route("/api/skills", get(api::list_skills).post(api::create_skill))
        // Static, so it wins over `/api/skills/{directory}` and a managed skill
        // may still be named "sync" (that route is PUT/DELETE only).
        .route("/api/skills/sync", post(api::sync_skills))
        .route("/api/skills/{source}/{directory}", get(api::read_skill))
        .route(
            "/api/skills/{source}/{directory}/adopt",
            post(api::adopt_skill),
        )
        .route(
            "/api/skills/{directory}",
            put(api::edit_skill).delete(api::delete_skill),
        )
        .route(
            "/api/sessions/restart-all",
            post(api::restart_all_sessions).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/orphan-cleanup/plan",
            post(super::orphan_session_cleanup::plan_orphan_sessions),
        )
        .route("/api/sessions/import/plan", post(api::plan_session_import))
        .route(
            "/api/sessions/import/apply",
            post(api::apply_session_import).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/import/launch",
            post(api::launch_session_import).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/worktree-cleanup/plan",
            post(api::plan_worktree_cleanup),
        )
        .route(
            "/api/sessions/worktree-cleanup/apply",
            post(api::apply_worktree_cleanup).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/resume-target",
            patch(api::set_resume_target).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/orphan-cleanup/apply",
            post(super::orphan_session_cleanup::apply_orphan_session_plan).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/archive-unused",
            post(api::archive_unused_sessions).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/empty-trash",
            post(api::empty_trash).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}",
            patch(api::rename_session)
                .delete(api::delete_session)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/group",
            patch(api::update_session_group).layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/surfaces", get(api::session_surfaces))
        .route(
            "/api/sessions/{id}/surfaces/{surface}/attach",
            post(api::attach_surface).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/surfaces/{surface}/detach",
            post(api::detach_surface).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/surfaces/{surface}/attachments",
            get(api::list_surface_attachments),
        )
        .route(
            "/api/sessions/{id}/mcp-access",
            patch(api::update_session_mcp_access).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/access-request",
            post(api::resolve_access_request).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/plugin-prompts/{prompt_id}",
            post(api::resolve_plugin_prompt).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/mcp-links/{peer}",
            delete(api::remove_session_link).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/diff/files",
            get(api::session_diff_files),
        )
        .route("/api/sessions/{id}/diff/file", get(api::session_diff_file))
        .route(
            "/api/sessions/{id}/diff/file/raw",
            get(api::session_diff_file_raw),
        )
        .route(
            "/api/sessions/{id}/file",
            get(api::session_file)
                .put(api::save_session_file)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
                .layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/file/raw", get(api::session_file_raw))
        .route(
            "/api/sessions/{id}/files",
            get(api::list_session_dir)
                .post(api::create_session_entry)
                .delete(api::delete_session_entry)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/files/move",
            post(api::move_session_entry).layer(read_only.clone()),
        )
        // Read-only runtime read: one Hello, one Snapshot, one clean close.
        .route("/api/runtime/read/ws", get(runtime_ws::runtime_ws))
        .route(
            "/api/sessions/status/ws",
            get(session_status_ws::session_status_ws),
        )
        .route(
            "/api/sessions/{id}/artifacts/{*path}",
            get(api::serve_session_artifact),
        )
        .route("/api/sessions/{id}/ensure", post(api::ensure_session))
        .route(
            "/api/sessions/terminal-attach",
            get(api::terminal_attach_target),
        )
        .route(
            "/api/sessions/{id}/send",
            post(api::send_message).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/paste-image",
            // A base64 screenshot blows past the global 1 MiB cap.
            post(api::paste_image)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024))
                .layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/output", get(api::read_output))
        .route(
            "/api/sessions/{id}/notifications",
            patch(api::update_session_notifications).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/diff-base",
            patch(api::update_session_diff_base)
                .post(api::set_session_diff_base)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/worktree-name",
            patch(api::set_worktree_name).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/projects",
            post(api::attach_session_project).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/pin",
            patch(api::update_session_pin).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/ignored",
            patch(api::update_session_ignored).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/hidden",
            patch(api::update_session_hidden).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/reclaim-ownership",
            post(api::reclaim_session_ownership).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/archive",
            patch(api::update_session_archive).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/access",
            patch(api::touch_session_access).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/snooze",
            patch(api::update_session_snooze).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/trash",
            post(api::trash_session).layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/restore", post(api::restore_session))
        .route(
            "/api/sessions/{id}/purge/abandon",
            post(api::abandon_purge).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/unread",
            patch(api::update_session_unread).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/stop",
            post(api::stop_session).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/stop-terminal",
            post(api::stop_terminal_session).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/smart-rename",
            post(api::force_smart_rename),
        )
        .route("/api/sessions/{id}/summarize", post(api::summarize_session))
        .route(
            "/api/sessions/{id}/account-targets",
            get(api::session_account_targets),
        )
        .route(
            "/api/sessions/{id}/acp-default-model",
            get(api::get_session_agent_default_model),
        )
        .route(
            "/api/sessions/{id}/start",
            post(api::start_session).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/restart",
            post(api::restart_session).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/recreate-container",
            post(api::recreate_container).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/terminal",
            post(api::ensure_terminal)
                .delete(api::kill_terminal)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/container-terminal",
            post(api::ensure_container_terminal).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/tools/ensure",
            post(api::ensure_tool).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/auxiliary/stop",
            post(api::stop_auxiliary).layer(read_only.clone()),
        )
        // Agents
        .route("/api/agents", get(api::list_agents))
        // Profiles
        .route(
            "/api/profiles",
            get(api::list_profiles)
                .post(api::create_profile)
                .layer(read_only.clone()),
        )
        .route("/api/profiles/{name}", delete(api::delete_profile))
        .route(
            "/api/profiles/{name}/settings",
            get(api::get_profile_settings)
                .patch(api::update_profile_settings)
                .layer(read_only.clone()),
        )
        .route(
            "/api/profiles/{name}/acp-defaults/{agent}/model",
            get(api::get_agent_default_model)
                .put(api::set_agent_default_model)
                .layer(read_only.clone()),
        )
        .route(
            "/api/profiles/{name}/rename",
            patch(api::rename_profile).layer(read_only.clone()),
        )
        .route(
            "/api/default-profile",
            patch(api::default_profile).layer(read_only.clone()),
        )
        .route("/api/filesystem/browse", get(api::browse_filesystem))
        .route("/api/filesystem/home", get(api::filesystem_home))
        .route("/api/git/branches", get(api::list_branches))
        .route("/api/git/worktrees", get(api::list_worktrees))
        .route("/api/git/is-repo", get(api::is_git_repo))
        .route(
            "/api/groups",
            get(api::list_groups)
                .post(api::create_group)
                .patch(api::move_group)
                .delete(api::delete_group)
                .layer(read_only.clone()),
        )
        .route(
            "/api/groups/collapse",
            patch(api::collapse_group).layer(read_only.clone()),
        )
        .route(
            "/api/groups/hide",
            patch(api::hide_group).layer(read_only.clone()),
        )
        .route("/api/reorder", post(api::reorder).layer(read_only.clone()))
        .route(
            "/api/projects",
            get(api::list_projects)
                .post(api::create_project)
                .layer(read_only.clone()),
        )
        .route(
            "/api/projects/{name}",
            patch(api::update_project)
                .delete(api::delete_project)
                .layer(read_only.clone()),
        )
        .route("/api/docker/status", get(api::docker_status))
        .route("/api/sandbox/image-status", get(api::sandbox_image_status))
        .route(
            "/api/sandbox/image-pull",
            post(api::sandbox_image_pull).layer(read_only.clone()),
        )
        .route(
            "/api/sandbox/image-pull/cancel",
            post(api::sandbox_image_cancel).layer(read_only.clone()),
        )
        .route(
            "/api/sandbox/image-dismiss",
            post(api::sandbox_image_dismiss).layer(read_only.clone()),
        )
        .route("/api/system/health", get(api::system_health))
        .route("/api/system/logs", get(api::get_logs))
        // Settings + themes
        .route(
            "/api/settings",
            get(api::get_settings)
                .patch(api::update_settings)
                .layer(read_only.clone()),
        )
        .route(
            "/api/settings/serve",
            patch(api::update_serve_settings).layer(read_only.clone()),
        )
        .route("/api/settings/schema", get(api::get_settings_schema))
        .route("/api/settings/resolved", get(api::get_settings_resolved))
        // The CityHall config bundle an admin hands to CityHall.
        .route("/api/cityhall/bundle", get(api::get_cityhall_bundle))
        .route("/api/cityhall/apply", post(api::apply_cityhall_bundle))
        .route(
            "/api/daemon/replaced-binary",
            post(api::report_replaced_binary),
        )
        .route("/api/daemon/restart", post(api::restart_daemon))
        .route("/api/tips", get(api::get_tips))
        .route(
            "/api/tips/show",
            post(api::set_show_tips).layer(read_only.clone()),
        )
        .route(
            "/api/app-state/tip-seen",
            post(api::mark_tip_seen).layer(read_only.clone()),
        )
        // Plugin management.
        .route("/api/plugins", get(api::list_plugins))
        // A live login session needs no device binding here; see `auth::UnboundClaim`.
        .route("/plugin-icons/{id}", get(api::serve_plugin_icon))
        .route(
            "/api/plugins/{id}/pages/{page_id}",
            get(api::serve_plugin_page),
        )
        .route(
            "/api/plugins/{id}/pages/{page_id}/ticket",
            post(api::mint_plugin_page_ticket),
        )
        .route(
            "/api/plugins/{id}/pages/{page_id}/search",
            get(api::search_plugin_page),
        )
        .route(
            "/api/plugins/{id}/pages/{page_id}/terminal",
            post(api::open_plugin_page_terminal).layer(read_only.clone()),
        )
        // Without sign-in, see `access::CREDENTIAL_FREE_ROUTES`.
        .route(
            "/api/plugins/{id}/files/{key}/{*path}",
            get(api::serve_plugin_page_file),
        )
        .route("/api/suggestions", get(api::get_suggestions))
        .route(
            "/api/suggestions/refresh",
            post(api::refresh_suggestions).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/checks/run",
            post(api::run_suggestion_checks).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/fix",
            post(api::run_suggestion_fix).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/dismiss",
            post(api::dismiss_suggestion).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/push",
            post(api::push_suggestion).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/undismiss",
            post(api::undismiss_suggestion).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/sources",
            patch(api::update_suggestion_source).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/prefs",
            patch(api::patch_suggestion_prefs).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/auto-start",
            put(api::put_suggestion_auto_start).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/presets",
            get(api::get_suggestion_presets)
                .put(api::put_suggestion_preset)
                .delete(api::delete_suggestion_preset)
                .layer(read_only.clone()),
        )
        .route("/api/suggestions/prepare", post(api::prepare_suggestion))
        .route(
            "/api/suggestions/start",
            post(api::start_suggestion).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/start-batch",
            post(api::start_suggestions).layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/mappings",
            get(api::list_suggestion_mappings)
                .put(api::put_suggestion_mapping)
                .delete(api::delete_suggestion_mapping)
                .layer(read_only.clone()),
        )
        .route(
            "/api/suggestions/projects",
            get(api::list_suggestion_projects),
        )
        .route("/api/plugins/commands", get(api::plugin_commands))
        .route(
            "/api/plugins/commands/{fqid}/invoke",
            post(api::invoke_plugin_command).layer(read_only.clone()),
        )
        .route("/api/plugins/ui-state", get(api::plugin_ui_state))
        .route("/api/plugins/updates", get(api::plugin_updates))
        .route("/api/plugins/discover", get(api::plugin_discover))
        .route("/api/plugins/details", get(api::plugin_details))
        .route(
            "/api/plugins/agent-extensions/offer",
            get(api::agent_extension_offer),
        )
        .route(
            "/api/plugins/agent-extensions/decision",
            post(api::decide_agent_extension).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/enabled",
            post(api::set_plugin_enabled).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/worker/restart",
            post(api::restart_plugin_worker).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/action",
            post(api::invoke_plugin_action).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/provider-calls/{name}",
            post(api::invoke_plugin_provider_call)
                .layer(axum::extract::DefaultBodyLimit::max(
                    2 * aoe_plugin_api::PROVIDER_CALL_MAX_BYTES,
                ))
                .layer(read_only.clone()),
        )
        .route("/api/plugins/{id}/sessions", get(api::plugin_sessions))
        .route("/api/plugins/{id}/panes/{pane_id}", get(api::plugin_pane))
        .route(
            "/api/plugins/{id}/settings/options/resolve",
            post(api::resolve_options),
        )
        .route(
            "/api/plugins/install/preview",
            post(api::preview_plugin_install).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/install",
            post(api::start_plugin_install).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/uninstall",
            post(api::start_plugin_uninstall).layer(read_only.clone()),
        )
        .route("/api/plugins/jobs/{job_id}", get(api::plugin_job_status))
        .route(
            "/api/plugins/{id}/update/preview",
            get(api::plugin_update_preview),
        )
        .route(
            "/api/plugins/{id}/update/apply",
            post(api::apply_plugin_update).layer(read_only.clone()),
        )
        .route(
            "/api/plugins/{id}/update/dismiss",
            post(api::dismiss_plugin_update).layer(read_only.clone()),
        )
        .route(
            "/api/setup",
            get(api::get_setup)
                .patch(api::patch_setup)
                .layer(read_only.clone()),
        )
        .route("/api/hooks/approve", post(api::approve_agent_hooks))
        .route(
            "/api/app-state/dismiss-update",
            post(api::dismiss_update).layer(read_only.clone()),
        )
        .route(
            "/api/app-state/web-ui-state",
            get(api::get_web_ui_state)
                .patch(api::patch_web_ui_state)
                .layer(read_only.clone()),
        )
        .route(
            "/api/app-state/volume-ignores-globs-acknowledged",
            post(api::mark_volume_ignores_globs_acknowledged),
        )
        .route(
            "/api/sandbox/volume-ignores-preview",
            get(api::preview_volume_ignores_globs),
        )
        .route(
            "/api/sandbox/login",
            get(api::get_sandbox_login)
                .post(api::start_sandbox_login)
                .delete(api::leave_sandbox_login)
                .layer(axum::extract::DefaultBodyLimit::max(
                    api::SANDBOX_LOGIN_CODE_BODY_LIMIT,
                ))
                .layer(read_only.clone()),
        )
        .route(
            "/api/sandbox/login/{login_id}",
            get(api::get_sandbox_login_outcome)
                .delete(api::cancel_sandbox_login)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sandbox/login/{login_id}/code",
            post(api::submit_sandbox_login_code)
                .layer(axum::extract::DefaultBodyLimit::max(
                    api::SANDBOX_LOGIN_CODE_BODY_LIMIT,
                ))
                .layer(read_only.clone()),
        )
        .route("/api/themes", get(api::list_themes))
        .route("/api/themes/{name}", get(api::get_resolved_theme))
        .route("/api/theme/current", get(api::get_current_theme))
        // Dedicated, non-elevated global-theme write.
        .route(
            "/api/theme",
            patch(api::update_theme).layer(read_only.clone()),
        )
        .route("/api/sounds/{event}", get(api::serve_sound))
        // Push notifications
        .route("/api/push/status", get(push::get_status))
        .route(
            "/api/push/vapid-public-key",
            get(push::get_vapid_public_key),
        )
        .route(
            "/api/push/subscribe",
            post(push::subscribe).layer(read_only.clone()),
        )
        .route("/api/push/unsubscribe", post(push::unsubscribe))
        .route("/api/push/test", post(push::test).layer(read_only.clone()))
        .route(
            "/api/push/action",
            post(push::action).layer(read_only.clone()),
        )
        // Login (second-factor auth)
        .route("/api/login", post(login::login_handler))
        .route("/api/login/elevate", post(login::elevate_handler))
        .route("/api/logout", post(login::logout_handler))
        .route("/api/login/status", get(login::login_status_handler))
        // Sign out every device (elevation-gated). See #1235.
        .route("/api/login/logout-all", post(login::logout_all_handler))
        // Revoke a single device's login session (elevation-gated).
        .route(
            "/api/login/sessions/{id}",
            delete(login::revoke_session_handler),
        )
        // Passkey (WebAuthn) sign-in. Register and delete are elevation-gated.
        .route(
            "/api/login/passkey/start",
            post(passkeys::login_start_handler),
        )
        .route(
            "/api/login/passkey/finish",
            post(passkeys::login_finish_handler),
        )
        .route(
            "/api/passkeys/register/start",
            post(passkeys::register_start_handler),
        )
        .route(
            "/api/passkeys/register/finish",
            post(passkeys::register_finish_handler),
        )
        .route("/api/passkeys", get(passkeys::list_handler))
        .route("/api/passkeys/{id}", delete(passkeys::delete_handler))
        // Devices.
        .route("/api/devices", get(login::devices_handler))
        // One-time codes for a new device; making and allowing one are elevation-gated.
        .route(
            "/api/login/device-codes",
            post(device_code::create_handler).layer(read_only.clone()),
        )
        .route(
            "/api/login/device-codes/{id}",
            get(device_code::status_handler).delete(device_code::close_handler),
        )
        .route(
            "/api/login/device-codes/{id}/allow",
            post(device_code::allow_handler).layer(read_only.clone()),
        )
        // Without sign-in, see `access::CREDENTIAL_FREE_ROUTES`.
        .route("/api/login/device/claim", post(device_code::claim_handler))
        .route(
            "/api/login/device/collect",
            post(device_code::collect_handler),
        )
        // About (version, auth status, read-only state)
        .route("/api/about", get(api::get_about))
        // Update status (latest release, available flag)
        .route("/api/system/update-status", get(api::get_update_status))
        .route(
            "/api/log-level",
            get(api::get_log_level)
                .patch(api::patch_log_level)
                .layer(read_only.clone()),
        )
        .route("/api/client-log", post(api::post_client_log))
        .route(
            "/api/speech",
            get(api::get_speech)
                .put(api::put_speech)
                .delete(api::delete_speech)
                .layer(read_only.clone()),
        )
        .route("/api/speech/models", get(api::get_speech_models))
        .route(
            "/api/speech/words",
            get(api::get_speech_words)
                .put(api::put_speech_word)
                .delete(api::delete_speech_word)
                .layer(read_only.clone()),
        )
        .route(
            "/api/speech/suggestions",
            get(api::get_speech_suggestions)
                .post(api::post_speech_suggestions)
                .patch(api::patch_speech_suggestions)
                .layer(read_only.clone()),
        )
        .route(
            "/api/speech/transcriptions",
            post(api::transcribe_speech)
                .layer(axum::extract::DefaultBodyLimit::max(
                    super::speech::MAX_WAV_BYTES,
                ))
                .layer(read_only.clone()),
        )
        // Voice configuration and session lifecycle.
        .route(
            "/api/voice",
            get(api::get_voice)
                .put(api::put_voice)
                .delete(api::delete_voice)
                .layer(read_only.clone()),
        )
        .route(
            "/api/voice/sessions",
            get(api::get_voice_session)
                .post(api::post_voice_session)
                .layer(read_only.clone()),
        )
        .route(
            "/api/voice/sessions/{id}/sdp",
            post(api::post_voice_sdp).layer(read_only.clone()),
        )
        .route(
            "/api/voice/sessions/{id}/end",
            post(api::post_voice_end).layer(read_only.clone()),
        )
        .route(
            "/api/voice/sessions/{id}/ws",
            get(api::voice_call_ws).layer(read_only.clone()),
        )
        // Telemetry consent (browser manages opt-in via the daemon; it never
        // posts to the telemetry backend directly).
        .route("/api/telemetry/status", get(api::get_telemetry_status))
        .route(
            "/api/telemetry/consent",
            post(api::set_telemetry_consent).layer(read_only.clone()),
        )
        .route("/api/telemetry/reset-id", post(api::reset_telemetry_id))
        .route(
            "/api/telemetry/seen",
            post(api::post_telemetry_seen).layer(read_only.clone()),
        )
        .route(
            "/api/telemetry/feature-use",
            post(api::post_telemetry_feature_use).layer(read_only.clone()),
        )
        .route(
            "/api/telemetry/structured-interaction",
            post(api::post_telemetry_structured_interaction).layer(read_only.clone()),
        )
        // Under `/api/`, so its socket gets the 401 of a machine endpoint too.
        .route(
            "/api/home-terminal",
            get(api::list_home_terminals)
                .post(api::open_home_terminal)
                .delete(api::close_home_terminal)
                .layer(read_only.clone()),
        )
        .route(
            "/api/home-terminal/live-ws",
            get(live_ws::live_home_terminal_ws),
        )
        // Terminal WebSockets (capture-streaming live view; the agent pane and
        // the paired host/container shells). The xterm PTY relay was removed.
        .route("/sessions/{id}/live-ws", get(live_ws::live_terminal_ws))
        .route(
            "/sessions/{id}/terminal/live-ws",
            get(live_ws::live_paired_terminal_ws),
        )
        .route(
            "/sessions/{id}/container-terminal/live-ws",
            get(live_ws::live_container_terminal_ws),
        );

    let app = app
        .route("/sessions/{id}/acp/ws", get(acp_ws::acp_ws))
        .route(
            "/api/sessions/{id}/acp/spawn",
            post(api::spawn_acp).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/restart",
            post(api::restart_acp)
                .layer(axum::middleware::from_fn(acp_restart_json))
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/install-agent",
            post(api::install_agent),
        )
        .route(
            "/api/sessions/{id}/acp/install-info",
            get(api::agent_install_info),
        )
        .route("/api/sessions/{id}/acp", delete(api::shutdown_acp))
        .route(
            "/api/sessions/{id}/acp/stop-worker",
            post(api::stop_acp_worker).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/switch-agent",
            post(api::switch_acp_agent).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/switch-provider",
            post(api::switch_acp_provider).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/prompt",
            // Prompt bodies carry inline base64 attachments, which blow past the global 1
            // MiB cap.
            post(api::acp_prompt)
                .layer(axum::extract::DefaultBodyLimit::max(28 * 1024 * 1024))
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/attachments/{attachment_id}",
            get(api::acp_attachment),
        )
        .route(
            "/api/sessions/{id}/acp/prompt/diff-comments",
            post(api::acp_prompt_diff_comments).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/cancel",
            post(api::acp_cancel).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/cancel/{if_turn_seq}",
            post(api::acp_cancel_turn).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/tasks/{task_id}/output",
            get(api::acp_task_output),
        )
        .route(
            "/api/sessions/{id}/acp/subagents/{child_id}/cancel",
            post(api::acp_cancel_subagent),
        )
        .route(
            "/api/sessions/{id}/acp/force_end_turn",
            post(api::acp_force_end_turn),
        )
        .route("/api/sessions/{id}/acp/files", get(api::acp_files))
        .route(
            "/api/sessions/{id}/acp/worker-log",
            get(api::acp_worker_log),
        )
        .route("/api/sessions/{id}/acp/replay", get(api::acp_replay))
        .route(
            "/api/sessions/{id}/acp/context-primer",
            get(api::acp_context_primer),
        )
        .route(
            "/api/sessions/{id}/acp/mode",
            post(api::acp_set_mode).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/config-option",
            post(api::acp_set_config_option).layer(read_only.clone()),
        )
        .route("/api/sessions/{id}/acp/enable", post(api::acp_enable))
        .route(
            "/api/sessions/{id}/acp/disable",
            post(api::acp_disable).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/terminal-check",
            get(api::acp_terminal_check),
        )
        .route(
            "/api/sessions/{id}/acp/scheduled-prompts",
            post(api::scheduled_prompts_update)
                .layer(read_only.clone())
                .get(api::scheduled_prompts_list),
        )
        .route(
            "/api/sessions/{id}/queue",
            post(api::queue_enqueue)
                .get(api::queue_list)
                .patch(api::queue_clear)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/queue/{promptId}",
            patch(api::queue_edit)
                .delete(api::queue_remove)
                .layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/queue/{promptId}/keep",
            post(api::queue_keep).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/approvals/{nonce}",
            post(api::resolve_approval).layer(read_only.clone()),
        )
        .route(
            "/api/sessions/{id}/acp/elicitations/{nonce}",
            post(api::resolve_elicitation).layer(read_only.clone()),
        )
        .route("/api/acp/agents", get(api::list_acp_agents))
        .route("/api/acp/prune/plan", post(api::plan_acp_prune))
        .route(
            "/api/acp/prune/apply",
            post(api::apply_acp_prune).layer(read_only.clone()),
        )
        .route("/api/acp/launches", get(api::list_acp_launches))
        .route("/api/acp/option-catalog", get(api::get_option_catalog))
        .route(
            "/api/acp/quickstart",
            post(api::apply_quickstart).layer(read_only.clone()),
        )
        .route(
            "/api/importable-sessions",
            get(api::list_importable_sessions),
        );

    let app = if state.mcp_config.enabled {
        app.route_service("/mcp", super::mcp::service(state.clone()))
    } else {
        app
    };
    // Served without `/mcp` whenever the secret exists, which a serving plugin implies.
    let app = if state.mcp_config.enabled || state.mcp_session_secret.is_some() {
        app.route_service(
            "/mcp/plugins/{plugin}/{server}",
            super::mcp_plugins::service(state.clone()),
        )
    } else {
        app
    };
    let app = if state.mcp_oauth_proxy_secret.is_some() {
        app.route_service(
            "/mcp/oauth/{key_id}",
            super::mcp_oauth_proxy::service(state.clone()),
        )
    } else {
        app
    };

    // Dashboard bundle (Vite build output) plus the SPA fallback.
    #[cfg(feature = "web")]
    let app = if state.core_only {
        app
    } else {
        app.route("/assets/{*path}", get(serve_asset))
            .route("/manifest.json", get(serve_public_file))
            .route("/sw.js", get(serve_public_file))
            .route("/icon-192.png", get(serve_public_file))
            .route("/icon-512.png", get(serve_public_file))
            .fallback(get(serve_index))
    };

    app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        super::runtime::mutation_scope,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        super::runtime::epoch_gate,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        cityhall_gate,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        auth::auth_middleware,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        access_policy,
    ))
    .layer(axum::middleware::from_fn_with_state(
        state.clone(),
        super::ingress::plaintext_gate,
    ))
    .layer(axum::middleware::from_fn(security_headers))
    .layer(axum::middleware::from_fn(http_request_span))
    .layer(compression_layer())
    .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
    // Outermost, so a refusal from any layer above still drains its body.
    .layer(axum::middleware::from_fn_with_state(
        state.shutdown.clone(),
        super::body_drain::drain_unread_body,
    ))
    .with_state(state)
}

/// gzip/zstd for JSON and text-like static assets (JS, CSS, HTML, SVG).
/// Upgrades, SSE, replay streams and binary assets carry other content types
/// and pass through untouched.
fn compression_layer() -> tower_http::compression::CompressionLayer<impl Predicate> {
    const COMPRESSIBLE: [&str; 6] = [
        "application/json",
        "text/javascript",
        "application/javascript",
        "text/css",
        "text/html",
        "image/svg+xml",
    ];
    let compressible = |_: axum::http::StatusCode,
                        _: axum::http::Version,
                        headers: &axum::http::HeaderMap,
                        _: &axum::http::Extensions| {
        headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| COMPRESSIBLE.iter().any(|t| v.starts_with(t)))
    };
    tower_http::compression::CompressionLayer::new()
        .no_br()
        .no_deflate()
        .compress_when(SizeAbove::new(1024).and(compressible))
}

/// Placeholder logged in place of a route template when axum matched no
/// route: the SPA fallback, and the 405 that fallback returns for a
/// non-GET method. A request whose *path* matched a registered route still
/// carries its template even when the method router rejects it, because
/// axum matches on path before it dispatches on method. The raw URI is never
/// substituted here: it is attacker- or user-controlled text, and the whole
/// point of [`log_route`] is that only strings we wrote ourselves reach the
/// log file.
pub(super) const UNMATCHED_ROUTE: &str = "<unmatched>";

/// Route template for a request, for logging only.
///
/// Deliberately never the raw URI. `aoe serve` puts the auth token in the
/// URL's query string, path segments carry session ids, and `debug.log` is a
/// file users paste into issue reports. `MatchedPath` is the template we
/// registered in [`build_router`] (`/api/sessions/{id}/acp/replay`), a
/// compile-time constant with no request data in it, so logging it cannot
/// leak a token or an id no matter what the client sent. Axum fills the
/// extension during routing, before any `Router::layer` middleware runs.
pub(super) fn log_route(request: &axum::extract::Request) -> &str {
    request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or(UNMATCHED_ROUTE, |m| m.as_str())
}

/// Longest client-supplied `X-Request-Id` we are willing to echo. A
/// correlation token needs far less; anything longer is a caller padding
/// every one of its log lines.
pub(super) const MAX_CLIENT_REQUEST_ID: usize = 64;

/// Whether a client-supplied `X-Request-Id` can be reused verbatim.
///
/// Held to the same rule as [`log_route`]. `request_id` is a field of the
/// completion event, so it renders under the default `show_spans = false`
/// formatter, and `HeaderValue::to_str` accepts any visible ASCII, spaces
/// and `=` included. An unfiltered value therefore lets an unauthenticated
/// caller (the event fires outside the auth layer) forge `status=` and
/// `path=` pairs on the very line #3402 added for triage, or pad every 4xx
/// line to churn the file through rotation. Anything outside a bounded
/// token charset is replaced by a generated uuid.
pub(super) fn is_log_safe_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CLIENT_REQUEST_ID
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(super) async fn acp_restart_json(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{header::CONTENT_TYPE, HeaderValue};
    if request
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|value| value == crate::acp::protocol::ACP_RESTART_CONTENT_TYPE)
    {
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    next.run(request).await
}

/// The request's `X-Request-Id`, generated or echoed, for handlers that report it.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

/// Middleware that wraps every request in an `http.request` span with a generated or echoed
/// `X-Request-Id`, then emits one completion event at the level matching the response
/// status.
pub(super) async fn http_request_span(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let rid = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| is_log_safe_request_id(v))
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    request.extensions_mut().insert(RequestId(rid.clone()));
    let method = request.method().clone();
    let route = log_route(&request).to_string();
    let span = tracing::debug_span!(
        target: "http.request",
        "http_request",
        request_id = %rid,
        method = %method,
        path = %route,
    );
    let start = std::time::Instant::now();
    let mut response = next.run(request).instrument(span).await;
    let latency_ms = start.elapsed().as_millis() as u64;
    let status = response.status().as_u16();
    // `tracing` resolves the level at compile time, so the branches cannot
    // share one call site; the macro keeps the field list written once.
    macro_rules! completed {
        ($level:ident) => {
            tracing::$level!(
                target: "http.request",
                request_id = %rid,
                method = %method,
                path = %route,
                status,
                latency_ms,
                "completed"
            )
        };
    }
    if status >= 500 {
        completed!(error);
    } else if status >= 400 {
        completed!(warn);
    } else {
        completed!(debug);
    }
    if let Ok(value) = rid.parse() {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_helpers::{capture_logs, vecs};
    use crate::server::test_support;

    /// #3402.
    #[tokio::test]
    async fn http_request_log_identifies_request_without_leaking_uri() {
        use tower::ServiceExt;
        const TOKEN: &str = "super-secret-token";
        const SESSION: &str = "sess-9f3a";

        let (_guard, buf) = capture_logs();

        // (request URI, expected level, expected `path` field, expected status)
        let cases = [
            (
                format!("/api/sessions/{SESSION}/acp/replay?token={TOKEN}"),
                "ERROR",
                "path=/api/sessions/{id}/acp/replay",
                "status=500",
            ),
            (
                format!("/api/sessions?token={TOKEN}"),
                "DEBUG",
                "path=/api/sessions",
                "status=200",
            ),
            // No route matched, so there is no template to log and the raw
            // URI must not be substituted for one.
            (
                format!("/nope/{SESSION}?token={TOKEN}"),
                "WARN",
                "path=<unmatched>",
                "status=404",
            ),
        ];

        // Drains the sink and returns the one `http.request` completion line,
        // ignoring whatever else the request happened to log.
        let take_line = || {
            let mut sink = buf.lock().unwrap();
            let log = String::from_utf8(sink.clone()).unwrap();
            sink.clear();
            log.lines()
                .find(|l| l.contains("http.request"))
                .unwrap_or_else(|| panic!("no http.request line in {log}"))
                .to_string()
        };

        for (uri, level, path_field, status) in cases {
            let app = axum::Router::new()
                .route(
                    "/api/sessions/{id}/acp/replay",
                    axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
                )
                .route("/api/sessions", axum::routing::get(|| async { "[]" }))
                .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
                .layer(axum::middleware::from_fn(http_request_span));
            let req = axum::http::Request::builder()
                .uri(&uri)
                .body(axum::body::Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap();

            let line = take_line();
            for expected in [level, path_field, status, "method=GET", "request_id="] {
                assert!(
                    line.contains(expected),
                    "{uri}: want {expected:?}, got {line}"
                );
            }
            for secret in [TOKEN, SESSION] {
                assert!(
                    !line.contains(secret),
                    "{uri}: leaked {secret:?} into {line}"
                );
            }
        }

        // The cases above pin the middleware itself; this pins its position in the real
        // stack, where a template exists only because axum routes the request before any
        // `Router::layer` middleware runs.
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vecs(&["localhost"]),
            vecs(&["http://localhost:8080"]),
            Some("real-token".to_string()),
        );
        let req = axum::http::Request::builder()
            .uri(format!("/api/sessions/{SESSION}/acp/replay?token={TOKEN}"))
            .header("host", "localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        test_support::build_router_for_test(state)
            .oneshot(req)
            .await
            .unwrap();
        let line = take_line();
        assert!(
            line.contains("path=/api/sessions/{id}/acp/replay"),
            "real router: got {line}"
        );
        for secret in [TOKEN, SESSION] {
            assert!(
                !line.contains(secret),
                "real router leaked {secret:?}: {line}"
            );
        }

        // `request_id` is client-supplied, and it lands on the same line as `path`, so it
        // is held to the same rule.
        let overlong = "x".repeat(MAX_CLIENT_REQUEST_ID + 1);
        let ids: [(&str, bool); 3] = [
            ("forged status=200 path=/pwned", false),
            (overlong.as_str(), false),
            // A uuid, which is what the dashboard's fetch interceptor sends.
            ("6f1c2b7e-0f2a-4a1e-9d3c-2b8f5a0c7d11", true),
        ];
        for (header, echoed) in ids {
            // Handlers see the id the line logs and the response echoes.
            let app = axum::Router::new()
                .route(
                    "/api/sessions",
                    axum::routing::get(|axum::Extension(id): axum::Extension<RequestId>| async {
                        id.0
                    }),
                )
                .layer(axum::middleware::from_fn(http_request_span));
            let req = axum::http::Request::builder()
                .uri("/api/sessions")
                .header("x-request-id", header)
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.oneshot(req).await.unwrap();
            let echoed_id = response.headers()["x-request-id"]
                .to_str()
                .unwrap()
                .to_string();
            let seen = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(seen, echoed_id.as_bytes(), "{header:?}");
            let line = take_line();
            assert!(line.contains(&format!("request_id={echoed_id}")), "{line}");
            assert_eq!(
                line.contains(&format!("request_id={header}")),
                echoed,
                "{header:?}: got {line}"
            );
            assert!(line.contains("request_id="), "no request id at all: {line}");
        }
    }

    /// Only large JSON and text-like assets are compressed; streams, other
    /// types and small bodies pass through byte-identical.
    #[tokio::test]
    async fn compression_skips_streams_binary_and_small_bodies() {
        use tower::ServiceExt;
        let big = "x".repeat(8192);
        let cases = [
            ("application/json", big.clone(), true),
            ("application/json; charset=utf-8", big.clone(), true),
            ("text/javascript; charset=utf-8", big.clone(), true),
            ("text/css", big.clone(), true),
            ("text/html; charset=utf-8", big.clone(), true),
            ("image/svg+xml", big.clone(), true),
            ("application/json", "{}".to_string(), false),
            ("text/event-stream", big.clone(), false),
            ("text/plain", big.clone(), false),
            ("application/octet-stream", big.clone(), false),
        ];
        for (content_type, body, compressed) in cases {
            let payload = body.clone();
            let app = axum::Router::new()
                .route(
                    "/",
                    axum::routing::get(move || async move {
                        ([(axum::http::header::CONTENT_TYPE, content_type)], payload)
                    }),
                )
                .layer(compression_layer());
            let req = axum::http::Request::builder()
                .uri("/")
                .header("accept-encoding", "gzip, zstd")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let encoded = resp.headers().contains_key("content-encoding");
            assert_eq!(encoded, compressed, "{content_type} len={}", body.len());
            if !compressed {
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                assert_eq!(bytes, body.as_bytes(), "{content_type}");
            }
        }
    }
}
