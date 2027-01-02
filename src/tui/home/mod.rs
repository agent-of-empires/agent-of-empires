//! Home view - main session list and navigation

pub(in crate::tui) const PREVIEW_WHEEL_MAX_BATCH: usize = 8;

mod ask;
pub(crate) mod bindings;
mod config_refresh;
mod creation;
mod dialogs;
#[cfg(test)]
mod file_watch_tests;
mod hover_preview;
pub(crate) use icons::get_indent;
pub(in crate::tui) mod icons;
mod input;
pub(crate) mod keybinds;
mod last_prompt;
mod layout;
mod lifecycle;
mod live_send;
mod live_send_prep;
mod operations;
mod overlays;
pub(in crate::tui) mod pane_focus;
pub(in crate::tui) mod panes;
mod persistence;
pub(in crate::tui) mod plugin_pages;
mod pollers;
mod preview;
mod profiles;
mod projects;
pub(crate) mod render;
mod reorder;
mod rows;
mod sandbox_login;
mod selection;
mod send;
pub(in crate::tui) mod session_filter;
mod status;
mod store_move;
mod suggested;
#[cfg(test)]
pub(in crate::tui) mod tests;
pub(crate) mod update_bar;
mod user_action;
mod watchers;

use std::collections::HashMap;

use ratatui::prelude::Rect;
use tui_input::Input;

use crate::session::{
    append_archived_section, append_archived_section_by_project, append_hidden_section,
    append_trash_section,
    config::{load_config, update_app_state, update_config, GroupByMode, SortOrder},
    flatten_tree, flatten_tree_all_profiles, resolve_config_or_warn, DefaultTerminalMode, Group,
    GroupTree, Instance, Item, Storage,
};
use crate::tmux::AvailableTools;

use super::dialogs::ServeView;
use super::dialogs::{
    AttachProjectDialog, ChangelogDialog, CommandPaletteDialog, ConfirmDialog, ContextMenuDialog,
    CreateHookFailedDialog, ExtensionInstallDialog, GroupDeleteOptionsDialog, GroupPickerDialog,
    HooksInstallDialog, InfoDialog, NewSessionData, NewSessionDialog, NoAgentsDialog,
    ProfilePickerDialog, ProjectSessionPickerDialog, ProjectsDialog, RenameDialog, RepoTrustDialog,
    RestartDialog, SessionFilterDialog, SnoozeDurationDialog, SortPickerDialog,
    UnifiedDeleteDialog, UpdateConfirmDialog, WelcomeDialog, WorktreeNameDialog,
};
use super::diff::DiffView;
use super::settings::SettingsView;
use super::structured_view::PromptDraft;

use self::icons::{
    ICON_ARCHIVED_SECTION, ICON_COLLAPSED, ICON_DELETING, ICON_DORMANT, ICON_ERROR, ICON_EXPANDED,
    ICON_HOME_TERMINAL, ICON_IDLE, ICON_PINNED, ICON_PLUGIN_PAGE, ICON_STOPPED, ICON_SUGGESTED,
    ICON_TERMINAL, ICON_TRASH_SECTION, ICON_UNKNOWN, ICON_UNREAD, UNREAD_DWELL,
};
use self::preview::{PreviewCache, PreviewSelection, PreviewTextView, PreviewTimings};
use self::rows::{project_group_key, project_view_path};
pub(super) use self::watchers::{
    log_legacy_duplicates_once, ConfigRefreshOrigin, ConfigWatchState, DiskWatchState,
    ReloadFailureState,
};
use self::watchers::{RELOAD_FAILED_TITLE, WATCHER_WARNING_TITLE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DragKind {
    ListDivider,
    StackedListDivider,
    PreviewSelect,
    SettingsScrollbar,
}

/// What the serve probe read: whether a web Daemon runs, and the URL a local browser opens.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ServeProbe {
    pub(super) running: bool,
    pub(super) url: Option<String>,
}

pub(super) struct GroupRenameContext {
    pub(super) old_path: String,
    pub(super) old_profile: String,
}

pub(super) struct SessionDialogTarget {
    session_id: String,
    source_profile: String,
    lifecycle_generation: u64,
}

pub(super) struct TrashDialogTarget {
    session_id: String,
    source_profile: String,
    lifecycle_generation: u64,
    epoch: String,
}

pub(super) struct SessionDeleteDialog {
    dialog: UnifiedDeleteDialog,
    target: SessionDialogTarget,
    request: crate::daemon::DeleteSessionBody,
}

pub(super) enum PermissionResponseTarget {
    Terminal(String),
    Declared {
        session_id: String,
        agent: crate::plugin::agent_integration::DeclaredAgent,
    },
    Structured {
        session_id: String,
        nonce: String,
    },
    Integration {
        session_id: String,
        snapshot: aoe_plugin_api::agent_integration::AgentIntegrationSnapshot,
    },
}

pub(super) enum MessageIntent {
    Send(String),
    RetryExisting { id: String, expected: String },
}

pub(super) enum StopIntent {
    Ordinary(String),
    Recovery { id: String, expected: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Structured,
    Terminal,
    Tool(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalMode {
    #[default]
    Host,
    Container,
}

pub(super) struct CreatingHookProgress {
    pub(super) hook_output: Vec<String>,
    pub(super) current_hook: Option<String>,
}

/// Cursor placement owed to the snapshot that reflects an archive toggle: the
/// view submits the change, and only the canonical stamp moves the row.
pub(super) struct PendingArchiveCursor {
    pub(super) id: String,
    pub(super) archived: bool,
    /// Where the cursor lands when the row sinks.
    pub(super) successor: Option<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("Native metadata for profile '{profile}', session '{id}' is not yet available")]
pub(super) struct CanonicalMetadataLag {
    profile: String,
    id: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct CanonicalMetadataConflict(String);

pub(super) struct CanonicalMetadataLagState {
    epoch: String,
    profile: String,
    id: String,
    first_seen: std::time::Instant,
}
pub(super) enum NamespaceIntent {
    Reveal {
        epoch: String,
        profile: String,
        id: String,
        generation: u64,
        created_at: String,
        group: String,
        attach: bool,
    },
    Plain,
    ProfileCreated(String),
    ProfileDeleted(String),
    /// `switch` turns the sort to Custom once a move under any sort but Custom commits
    /// the order on screen with it.
    ReorderSession {
        id: String,
        switch: Option<reorder::OrderChange>,
    },
    ReorderGroup {
        switch: Option<reorder::OrderChange>,
    },
    ArchiveUnused,
}

pub(super) enum CreationConfirmation {
    Receipt(crate::daemon::MutationReceipt<crate::daemon::SessionResponse>),
    Canonical(crate::daemon::SessionResponse),
}

/// What the wizard submitted, kept so a creation refused by its `on_create` hook can be sent
/// again without re-filling the form.
#[derive(Clone)]
pub(super) struct CreationRequest {
    pub(super) data: NewSessionData,
    pub(super) trust_hooks: Option<bool>,
    pub(super) trust_review: Option<crate::daemon::CreationTrustFingerprint>,
    pub(super) skip_on_create: bool,
}

/// A display-only creation placeholder and its retained completion proof.
pub(super) struct PendingCreation {
    pub(super) request: CreationRequest,
    /// The daemon's session id, known once a reservation or progress entry
    /// names this creation.
    pub(super) daemon_id: Option<String>,
    /// Stable caller identity; never match another session by title/profile.
    pub(super) request_key: String,
    pub(super) origin_epoch: String,
    pub(super) cancel_requested: bool,
    pub(super) cancel_sent: bool,
    pub(super) outcome_unknown: bool,
    pub(super) confirmation: Option<CreationConfirmation>,
    pub(super) reload_retry_at: Option<std::time::Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PassiveSynced {
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) window_rows: u16,
    pub(super) adopted_at: std::time::Instant,
}

/// Keys typed while a row's mount connects, kept in submit order. Each Enter
/// freezes the segment before it, so editing can only reach the draft after the
/// last one.
#[derive(Default)]
pub(super) struct PendingStructuredInput {
    completed: Vec<PromptDraft>,
    draft: PromptDraft,
}

impl PendingStructuredInput {
    pub(super) fn push_draft(&mut self, draft: PromptDraft) {
        self.draft.append(draft, "");
    }

    pub(super) fn push_str(&mut self, text: &str) {
        if !text.is_empty() {
            self.draft.text.push_str(text);
            self.draft.id = None;
        }
    }

    pub(super) fn backspace(&mut self) {
        if self.draft.text.pop().is_some() {
            self.draft.id = None;
        }
    }

    /// An empty Enter submits nothing, matching the composer it replays into,
    /// which trims the text before it decides.
    pub(super) fn submit(&mut self) {
        if !self.draft.text.trim().is_empty() {
            self.completed.push(std::mem::take(&mut self.draft));
        }
    }

    pub(super) fn has_draft(&self) -> bool {
        !self.draft.text.is_empty()
    }

    pub(super) fn take_draft(&mut self) -> PromptDraft {
        std::mem::take(&mut self.draft)
    }

    pub(super) fn has_completed(&self) -> bool {
        !self.completed.is_empty()
    }

    pub(super) fn into_parts(self) -> (Vec<PromptDraft>, PromptDraft) {
        (self.completed, self.draft)
    }

    #[cfg(test)]
    pub(super) fn from_parts(completed: Vec<String>, draft: String) -> Self {
        Self {
            completed: completed
                .into_iter()
                .map(|text| PromptDraft { text, id: None })
                .collect(),
            draft: PromptDraft {
                text: draft,
                id: None,
            },
        }
    }

    /// Every buffered prompt, one per line, the way the replay types them into
    /// the composer.
    #[cfg(test)]
    pub(super) fn text(&self) -> String {
        let mut text = self
            .completed
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !self.draft.text.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&self.draft.text);
        }
        text
    }
}

pub(in crate::tui) struct ReadyNativeAttachment {
    pub id: String,
    pub tmux_name: String,
    pub recovery: Option<crate::tui::session_feed::RecoveryPane>,
    pub input_pane: Option<crate::session::LegacyToolObservation>,
    pub lease: crate::tui::session_feed::NativeLease,
    /// What the caller asked to do with this pane once it was ready.
    pub intent: crate::tui::home::panes::PaneIntent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct ConfirmationToken {
    dialog: u64,
    input: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct HomeRowsPaint {
    revision: u64,
    cursor: usize,
    search_bar_visible: bool,
    list_width: u16,
    list_height: Option<u16>,
    sidebar_position: crate::session::config::SidebarPosition,
    sidebar_collapsed: bool,
    narrow_layout: crate::session::config::NarrowLayout,
    show_diagnostics: bool,
    show_shortcut_bar: bool,
    show_last_prompt: bool,
    non_live_overlay: bool,
}

#[derive(PartialEq, Eq)]
enum RowClickTarget {
    Session(String),
    Suggested,
    PluginPage {
        plugin: String,
        page: String,
    },
    Group {
        path: String,
        profile: Option<String>,
    },
}

struct RowClick {
    at: std::time::Instant,
    row: u16,
    target: RowClickTarget,
}

pub struct HomeView {
    pub(super) storages: HashMap<String, Storage>,
    pub(super) active_profile: Option<String>,
    instances: indexmap::IndexMap<String, Instance>,
    /// Repository paths in the shared Custom order of the Repository headers.
    repository_order: Vec<String>,
    /// The Daemon's grouping and sort as of the last applied snapshot. Cleared on reconnect,
    /// so the new connection's first value is adopted.
    pub(in crate::tui) observed_sidebar_view: Option<crate::session::config::SidebarView>,
    /// A web dashboard applies a plugin sort in place of the shared one.
    pub(super) web_plugin_sort: bool,
    /// An order write that offers Undo once it commits.
    pending_order_change: Option<reorder::OrderChange>,
    /// What "Undo switch to Custom" writes back.
    order_undo: Option<reorder::UndoPoint>,
    /// The sort an Undo is writing back, kept until that write settles.
    sort_restore: Option<reorder::SortRestore>,
    /// Bumped by each sort shown or picked, so a move can tell a sort picked since it began
    /// even when the value came back.
    sort_changes: u64,
    session_feed_reload_retry_at: Option<std::time::Instant>,
    session_feed_failed_cursor: Option<crate::daemon::RuntimeCursor>,
    canonical_metadata_lag: Option<CanonicalMetadataLagState>,
    pending_created_attach: Option<(String, String, String, u64, String)>,
    retained_reveal: Option<NamespaceIntent>,
    runtime_diagnostics: Vec<crate::daemon::OwnerLoadDiagnostic>,
    pub(super) group_trees: HashMap<String, GroupTree>,
    pub(super) legacy_duplicate_reports: Vec<crate::session::DuplicateIdReport>,
    pub(super) flat_items: Vec<Item>,

    pub(super) cursor: usize,
    pub(super) selected_session: Option<String>,
    pub(super) selected_group: Option<String>,
    pub(super) selected_group_profile: Option<String>,
    pub(super) view_mode: ViewMode,
    /// Whether the terminal-view last-prompt footer (toggled with `Ctrl+L`) is on.
    pub(super) show_last_prompt: bool,
    /// Latest last-prompt scrape adopted for rendering. Module-private: only the
    /// `home` submodules touch it.
    last_prompt_cache: Option<last_prompt::LastPromptCache>,
    /// Drop-box a background scrape thread writes into, keeping `capture-pane` off
    /// the render/input path.
    last_prompt_slot: last_prompt::LastPromptSlot,
    /// Whether a background last-prompt scrape is currently running.
    last_prompt_in_flight: bool,
    pub(super) sort_order: SortOrder,
    pub(super) group_by: GroupByMode,
    pub(super) row_tag_mode: crate::session::config::RowTagMode,
    pub(super) one_letter_profile_tags: bool,
    pub(super) show_activity_age: bool,
    pub(super) show_structured_badge: bool,
    /// Forward captured OSC 52 writes unless `[tmux] clipboard` is disabled.
    /// Tmux's own clipboard options cannot govern this in-process path.
    pub(super) agent_clipboard_forward: bool,
    pub(super) hyperlink_cells: crate::tui::hyperlink::SharedHyperlinks,
    pub(super) vt_live_enabled: bool,
    pub(super) project_group_collapsed: HashMap<String, bool>,
    pub(super) registered_projects: Vec<crate::session::Project>,

    pub(super) show_help: bool,
    pub(super) help_scroll: u16,
    pub(super) new_dialog: Option<NewSessionDialog>,
    pub(super) confirm_dialog: Option<ConfirmDialog>,
    /// Prompt membership, cleared on confirmation or cancellation.
    pub(super) pending_archive_group_ids: Option<Vec<String>>,
    pub(super) unified_delete_dialog: Option<SessionDeleteDialog>,
    pub(super) group_delete_options_dialog: Option<GroupDeleteOptionsDialog>,
    pub(super) rename_dialog: Option<RenameDialog>,
    pub(super) worktree_name_dialog: Option<WorktreeNameDialog>,
    pub(super) new_group_dialog: Option<crate::tui::dialogs::NewGroupDialog>,
    pub(super) restart_dialog: Option<RestartDialog>,
    pub(super) context_menu: Option<ContextMenuDialog>,
    pub(super) group_rename_context: Option<GroupRenameContext>,
    pub(super) session_dialog_target: Option<SessionDialogTarget>,
    pub(super) repo_trust_dialog: Option<RepoTrustDialog>,
    /// A creation refused by its `on_create` hook, and the request its choices resubmit.
    pub(super) create_hook_failed: Option<(CreateHookFailedDialog, CreationRequest)>,
    pub(super) pending_repo_trust_data: Option<NewSessionData>,
    /// Canonical daemon-reviewed configuration fingerprint for the pending
    /// approval. Approval is never persisted locally before daemon validation.
    pub(super) pending_repo_trust_fingerprint: Option<crate::daemon::CreationTrustFingerprint>,
    /// Create without setup, carried through the trust prompt a resubmit reopened.
    pub(super) pending_repo_trust_skip_on_create: bool,
    /// The setup-failed dialog whose resubmit reopened the trust prompt, so an answer the
    /// daemon link refuses returns to it instead of losing the request.
    pub(super) pending_repo_trust_recovery: Option<CreateHookFailedDialog>,
    pub(super) hooks_install_dialog: Option<HooksInstallDialog>,
    pub(super) pending_hooks_install_data: Option<NewSessionData>,
    /// The first-use offer for the agent's companion extension, and the
    /// creation it holds until the user answers.
    pub(super) extension_install_dialog: Option<ExtensionInstallDialog>,
    pub(super) pending_extension_install_data: Option<NewSessionData>,
    /// The Daemon's answer to the offer asked for a pending creation.
    pub(super) pending_extension_offer: Option<PendingExtensionOffer>,
    /// The answer on its way to the Daemon, and what to report when it lands.
    pub(super) pending_extension_decision: Option<PendingExtensionDecision>,
    pub(super) volume_ignores_glob_dialog: Option<ConfirmDialog>,
    pub(super) pending_volume_ignores_glob_data: Option<NewSessionData>,
    pub(super) welcome_dialog: Option<WelcomeDialog>,
    /// Set when the welcome hands first run to the dashboard; read after the TUI exits.
    pub(super) browser_handoff: Option<crate::tui::first_run::BrowserHandoff>,
    pub(super) no_agents_dialog: Option<NoAgentsDialog>,
    pub(super) changelog_dialog: Option<ChangelogDialog>,
    pub(super) info_dialog: Option<InfoDialog>,
    /// Unknown mutation selected for explicit, operator-confirmed resolution.
    pub(super) pending_indeterminate_resolution: Option<String>,
    /// Every unknown-outcome id awaiting resolution, as `(id, message)`.
    /// The head is the one `pending_indeterminate_resolution` is showing; a
    /// batch of failures must unlock every quarantined row, not just the
    /// first, so the rest wait here instead of being dropped.
    pub(super) pending_indeterminate_queue: Vec<(String, String)>,
    pub(super) snooze_duration_dialog: Option<SnoozeDurationDialog>,
    pub(super) pending_snooze_session: Option<String>,
    pub(super) profile_picker_dialog: Option<ProfilePickerDialog>,
    pub(super) group_picker_dialog: Option<GroupPickerDialog>,
    pub(super) sort_picker_dialog: Option<SortPickerDialog>,
    pub(super) attach_project_dialog: Option<AttachProjectDialog>,
    pub(super) project_session_picker_dialog: Option<ProjectSessionPickerDialog>,
    pub(super) projects_dialog: Option<ProjectsDialog>,
    pub(super) plugin_manager_dialog: Option<crate::tui::dialogs::PluginManagerDialog>,
    pub(super) skills_manager_dialog: Option<crate::tui::dialogs::SkillsManagerDialog>,
    pub(super) sandbox_login_dialog: Option<super::dialogs::SandboxLoginDialog>,
    /// The login the dialog shows; dropped (and so cancelled) with it.
    pub(super) sandbox_login_poller: Option<super::sandbox_login_poller::SandboxLoginPoller>,
    /// Cancelled logins whose helpers are still being cleaned up: quitting waits for them,
    /// within one deadline shared with the live login.
    pub(super) sandbox_login_retiring: Vec<super::sandbox_login_poller::Retiring>,
    pub(super) sandbox_login_clock: super::sandbox_login_poller::QuitClock,
    /// What the open dialog logs in, resolved once when it opened.
    pub(super) sandbox_login_selection: Option<sandbox_login::LoginSelection>,
    pub(super) mcp_login_dialog: Option<super::dialogs::McpLoginDialog>,
    pub(super) command_palette: Option<CommandPaletteDialog>,
    pub(super) serve_view: Option<ServeView>,
    pub(super) serve_jobs: super::dialogs::ServeJobs,
    pub(super) connections_view: Option<super::dialogs::ConnectionsView>,
    pub(super) pending_dashboard_launch: Option<super::dialogs::ServeLaunchRequest>,
    pub(super) pending_dashboard_stop: Option<super::app::DashboardStopRequest>,
    pub(super) dashboard_launch: Option<super::dialogs::DashboardLaunch>,
    pub(super) dashboard_stop: Option<super::dialogs::DashboardStop>,
    pub(super) update_confirm_dialog: Option<UpdateConfirmDialog>,
    /// Whether the line on Home asks the usage-count question.
    pub(super) telemetry_ask: bool,
    /// How many unused Sessions the user just archived, while the line offers to do it for them.
    pub(super) archived_unused: Option<usize>,
    /// Click targets on that line: `true` for its `+` answer, `false` for `-`.
    pub(super) home_ask_targets: Vec<(bool, Rect)>,
    /// Pending setting notices the schema can describe, oldest first; the first one shows.
    pub(super) setting_notices: Vec<crate::session::config::SettingNotice>,
    /// Click target of `dismiss` on that line while it is drawn.
    pub(super) setting_notice_dismiss: Option<Rect>,
    pub(super) tips_dialog: Option<super::dialogs::TipsDialog>,
    pub(super) tips_unseen: usize,
    pub(super) pending_tip_pop: Option<&'static crate::tips::Tip>,
    pub(super) tips_badge_rect: Option<ratatui::layout::Rect>,
    pub(super) tips_badge_hovered: bool,
    /// The sidebar header's web dashboard link, when drawn.
    pub(super) web_link_rect: Option<Rect>,
    pub(super) web_link_hover: crate::tui::components::hover::HoverState,
    pub(super) send_message_dialog: Option<super::dialogs::SendMessageDialog>,
    pub(super) permission_response_dialog: Option<super::dialogs::PermissionResponseDialog>,
    pub(super) agent_question_dialog: Option<super::dialogs::AgentQuestionDialog>,
    pub(super) pending_permission_response: Option<PermissionResponseTarget>,
    pub(super) pending_message: Option<MessageIntent>,
    pub(super) operation_retry_drafts: HashMap<String, String>,
    pub(super) pending_send_target: live_send::LiveSendTarget,
    pub(super) pending_live_send_target: live_send::LiveSendTarget,
    pending_native_attachment: Option<panes::PendingNativeAttachment>,
    pub(super) live_send: Option<live_send::LiveSendState>,
    pub(super) live_send_worker: Option<live_send::LiveSendWorker>,
    pub(super) preview_capture_worker: Option<live_send::LiveCaptureWorker>,
    pub(super) preview_capture_target: Option<String>,
    pub(super) preview_worker_pulse: Option<(u64, std::time::Instant)>,
    pub(super) preview_wake: std::sync::Arc<tokio::sync::Notify>,
    pub(super) live_send_last_resize: Option<(u16, u16)>,
    pub(super) live_send_resize_retry_at: Option<std::time::Instant>,
    pub(super) live_send_pending_leader: bool,
    pub(super) hover_cell: Option<(u16, u16)>,
    pub(super) status_flash: Option<overlays::StatusFlash>,
    pub(super) live_send_ctrl_c_flash_until: Option<std::time::Instant>,
    /// Whether the last frame drew the update bar; a takeover view hides it.
    pub(super) update_bar_drawn: bool,
    /// Session whose live control another window took, until the selection moves or live
    /// mode starts again.
    pub(super) live_takeover: Option<live_send::TakenLive>,
    pub(super) sidebar_collapsed: bool,
    pub(super) sidebar_position: crate::session::config::SidebarPosition,

    pub(super) narrow_layout: crate::session::config::NarrowLayout,
    pub(super) narrow_breakpoint: u16,
    pub(super) passive_pane_synced: std::collections::HashMap<String, PassiveSynced>,
    pub(super) passive_pane_declined:
        std::collections::HashMap<String, ((u16, u16), std::time::Instant)>,
    pub(super) passive_pane_queued: std::collections::HashMap<String, (u16, u16)>,
    pub(super) passive_fleet_armed: Option<Vec<(String, u16, u16)>>,
    /// Resize only when geometry repeats on two refreshes, so a one-frame toast can't resize the agent twice.
    pub(super) preview_pane_pending: Option<(String, u16, u16)>,
    hover_preview: hover_preview::HoverPreview,
    pub(super) pending_paste: Option<String>,
    /// Input for a row whose mount is still connecting, split at each Enter.
    pub(super) pending_paste_for_structured_view: HashMap<String, PendingStructuredInput>,
    pub(super) pending_attach_after_warning: Option<String>,
    /// A send refused at delivery, reopened with its text once its refusal is dismissed:
    /// the session, target, title and message.
    pub(super) refused_send: Option<(String, live_send::LiveSendTarget, String, String, String)>,
    /// Text of a superseded send, keyed by session and target.
    pub(super) send_drafts: HashMap<(String, live_send::LiveSendTarget), String>,
    pub(super) pending_stop_session: Option<StopIntent>,
    /// Target captured when the auxiliary stop confirmation opens.
    pub(super) pending_stop_auxiliary: Option<(String, crate::daemon::StopAuxiliaryBody)>,
    pending_legacy_tool_preparation: Option<panes::PendingLegacyToolPreparation>,
    pub(super) pending_image_pull: Option<String>,
    /// A running sandbox image pull whose line Ctrl+X hid; the key line keeps its progress.
    pub(crate) hidden_pull: Option<crate::containers::pull_progress::ProgressSnapshot>,
    /// Checkbox keys the last submitted confirm dialog had checked.
    pub(super) confirm_checked: Vec<&'static str>,
    pub(super) pending_switch_view_session: Option<String>,

    pub(in crate::tui) structured_preview:
        Option<crate::tui::structured_view::embedded::EmbeddedView>,
    pub(in crate::tui) structured_preview_pending: bool,
    /// The selected row whose explicitly requested composer awaits its mount.
    /// Unlike the background preview flag, it owns input in any display mode.
    pub(in crate::tui) structured_mount_activate: Option<String>,
    /// The row whose requested composer awaits buffered input replay.
    /// During Fresh settlement it can still own the next key without a view.
    pub(in crate::tui) structured_paste_drain: Option<String>,
    pub(in crate::tui) retained_preview:
        Option<crate::tui::structured_view::embedded::RetainedView>,
    pub(in crate::tui) retained_focus: Option<(String, u64)>,
    pub(in crate::tui) retained_scroll_offset: usize,
    /// The last frame painted the mounted structured transcript into the preview, so
    /// `preview_text_view` maps transcript rows rather than the tmux capture.
    pub(super) structured_transcript_painted: bool,
    pub(in crate::tui) presentation_ready: bool,
    rows_revision: u64,
    pub(in crate::tui) painted_rows: Option<HomeRowsPaint>,
    presented_rows: Option<HomeRowsPaint>,
    pub(in crate::tui) painted_confirmation: Option<ConfirmationToken>,
    pub(super) presented_confirmation: Option<ConfirmationToken>,
    pub(super) confirmation_input_revision: u64,
    /// Exact canonical purge owner captured when Force Remove confirmation opens.
    pub(super) pending_force_remove_session: Option<(String, std::num::NonZeroU64)>,
    pub(super) pending_trash_session: Option<TrashDialogTarget>,
    pub(super) pending_dialog_click_action: Option<crate::tui::app::Action>,
    pub(super) search_active: bool,
    pub(super) search_query: Input,
    pub(super) search_matches: Vec<usize>,
    pub(super) search_match_index: usize,

    pub(super) available_tools: AvailableTools,
    pub(super) plugin_ui: crate::tui::plugin_ui_poller::PluginUiState,
    pub(super) command_palette_target_session: Option<String>,
    /// Daemon-resolved provider display names for sessions started from a suggestion.
    pub(super) suggestion_provider_names: HashMap<String, String>,
    pub(super) show_diagnostics: bool,
    pub(super) show_shortcut_bar: bool,
    pub(super) show_terminal_row: bool,
    pub(super) preview_link_prefixes: Vec<String>,
    pub(super) metrics_poller: super::metrics_poller::MetricsPoller,
    pub(super) pending_metrics_refresh: bool,
    pub(super) metrics: crate::process::metrics::MetricsSnapshot,
    pub(super) system_health_open: bool,
    pub(super) system_health_scroll: usize,
    pub(super) diagnostics_area: Rect,
    pub(super) diagnostics_hovered: bool,
    pub(super) system_health_tip_high_samples: u8,
    pub(super) system_health_tip_earned: bool,
    pub(super) system_health_discovered: bool,

    // Canonical subscription and native command lane.
    pub(super) sidebar_source: super::session_feed::SidebarSource,
    /// Why the Daemon couldn't be reached, shown on the offline takeover.
    runtime_failure_reason: Option<String>,
    /// What the offline takeover says and offers while disconnected.
    pub(super) offline_attention: super::dialogs::DaemonAttention,
    pub(super) session_feed: super::session_feed::SessionFeed,
    pending_namespace_intent: Option<NamespaceIntent>,
    namespace_unknown_message: Option<String>,
    runtime_outcome_messages: Vec<String>,
    // Feed application before input records these without opening an unseen modal.
    defer_runtime_dialogs: bool,
    deferred_refusal_dialog: Vec<(String, live_send::LiveSendTarget, String)>,
    runtime_command_diagnostics: Vec<String>,
    runtime_command_prompts: Vec<String>,
    namespace_dialog_pending: bool,
    retained_reveal_dialog_pending: bool,
    attach_project_progress: Option<String>,
    attach_project_failed: bool,
    pub(super) structured_pending_approvals: HashMap<String, Vec<crate::daemon::PendingApproval>>,
    /// Pending approvals for pane runtimes, which answer through the integration
    /// dialog and need its `accepted_decision`/`retry` metadata.
    pub(super) integration_pending_approvals: HashMap<String, Vec<crate::daemon::PendingApproval>>,
    /// Display-only child rows under a structured session's row, with the
    /// session's total subagent count, by session id.
    pub(super) structured_subagents: HashMap<String, (Vec<crate::daemon::SubagentSummary>, usize)>,
    pub(super) structured_approval_poller: super::approval_poller::StructuredApprovalPoller,

    // Daemon start reservations: the daemon runs the start and its canonical
    // snapshot drives the row; see `apply_restart_results`.
    /// Sessions awaiting a daemon start snapshot (see `apply_restart_results`).
    pub(super) restart_in_flight: std::collections::HashSet<String>,
    // Keep pre-Fresh input separate until a definite rejection allows restoring it.
    pub(super) fresh_restart_in_flight: HashMap<
        String,
        (
            crate::tui::session_feed::MutationConfirmation,
            Option<PendingStructuredInput>,
        ),
    >,

    /// The creation this view submitted to the daemon and still displays. The
    /// daemon owns provisioning, hooks, and the committed row.
    pub(super) pending_creation: Option<PendingCreation>,

    pub(super) creating_hook_progress: HashMap<String, CreatingHookProgress>,
    pub(super) creating_stub_id: Option<String>,

    /// Cursor placement owed to the applied snapshot after an archive toggle.
    pub(super) pending_archive_cursor: Option<PendingArchiveCursor>,

    pub(super) preview_cache: PreviewCache,
    pub(super) terminal_preview_cache: PreviewCache,
    pub(super) container_terminal_preview_cache: PreviewCache,
    pub(super) tool_preview_cache: PreviewCache,
    pub(super) plugin_page_cache: PreviewCache,
    pending_plugin_page: Option<plugin_pages::PendingPluginPage>,
    /// Lists the home terminal's row while it is selected, also when the setting hides it.
    home_terminal_kept: bool,
    /// The page whose restart is being confirmed.
    pub(super) pending_page_restart: Option<crate::plugin::ui_state::TerminalPage>,

    pub(super) preview_timings: PreviewTimings,
    pub(super) preview_scroll_offset: u16,
    pub(super) preview_explicit_tail: bool,
    pub(super) preview_area: Rect,
    /// Output sub-rect of `preview_area` (minus the info header); tmux panes are sized to it.
    pub(super) preview_pane_area: Rect,
    pub(super) preview_visible_rows: usize,
    pub(super) preview_text_view: PreviewTextView,
    /// The half of a split that isn't focused; empty while it has no pane on screen.
    pub(super) split_passive_view: PreviewTextView,
    pub(in crate::tui) preview_outer_area: Rect,
    /// What the last frame drew into those areas; `None` while it shows a hovered row.
    drawn_preview: Option<pane_focus::PreviewView>,
    pub(super) diff_area: Rect,
    pub(super) list_area: Rect,
    pub(super) list_inner_area: Rect,
    pub(super) shelf_inner_area: Rect,
    pub(super) collapse_button_area: Rect,
    pub(super) expand_strip_area: Rect,
    pub(super) footer_buttons: Vec<(crossterm::event::KeyEvent, Rect)>,
    pub(super) footer_hover: Option<crossterm::event::KeyEvent>,
    pub(super) mouse_pos: Option<(u16, u16)>,
    last_click: Option<RowClick>,

    pub(super) last_preview_click: Option<(std::time::Instant, u16, u16)>,

    pub(super) unread_dwell: Option<(String, std::time::Instant)>,

    pub(super) manual_unread_hold: Option<String>,

    pub(super) terminal_modes: HashMap<String, TerminalMode>,
    pub(super) default_terminal_mode: TerminalMode,
    /// `sandbox.enabled_by_default`: with it on, new sessions use a sandbox.
    pub(in crate::tui) sandbox_by_default: bool,

    pub(super) idle_decay_window: std::time::Duration,

    pub(super) strict_hotkeys: bool,

    pub(super) confirm_before_quit: bool,

    pub(super) host_tab_title: bool,

    pub(super) active_tui_count: usize,
    pub(super) serve_running: bool,
    /// The running dashboard's local browser URL, from the same probe as `serve_running`.
    pub(super) serve_url: Option<String>,
    pub(super) serve_probe: crate::tui::worker::Worker<(), ServeProbe>,
    pub(super) serve_probe_in_flight: bool,

    pub(super) settings_view: Option<SettingsView>,
    pub(super) settings_close_confirm: bool,

    pub(super) diff_view: Option<DiffView>,
    pub(super) suggestions_view: Option<super::suggestions::SuggestionsView>,

    pub(super) list_width: u16,
    pub(super) list_height: Option<u16>,

    pub(super) divider_col: Option<u16>,
    pub(super) divider_row: Option<u16>,
    pub(super) main_area_width: u16,
    pub(super) main_area_height: u16,
    pub(super) drag_state: Option<DragKind>,

    pub(super) mouse_forward_btn: Option<u16>,
    pane_press: Option<pane_focus::PanePress>,
    held_input: Option<pane_focus::Held>,

    pub(super) hover_forward_cell: Option<(u16, u16)>,

    pub(super) preview_drag_pos: Option<(u16, u16)>,

    pub(super) preview_autoscroll_at: Option<std::time::Instant>,

    pub(super) preview_selection: Option<PreviewSelection>,
    pub(super) preview_click_seed: Option<u16>,

    /// Copy text is read from the next frame's buffer; after `draw` returns the buffers are swapped.
    pub(super) preview_copy_pending: bool,

    pub(super) preview_copy_text: Option<String>,

    pub(super) show_preview_info: bool,

    /// Preview the agent above its paired terminal; `view_mode` picks the focused half.
    pub(super) split_terminal: bool,
    pub(super) split_terminal_height_percent: u16,
    pub(super) split_terminal_min_width: u16,
    pub(super) split_terminal_min_height: u16,
    /// Captures whichever split half is not focused; the focused half uses
    /// `preview_capture_worker` like a single preview.
    pub(super) split_capture_worker: Option<live_send::LiveCaptureWorker>,
    pub(super) split_capture_target: Option<String>,
    pub(super) archived_section_collapsed: bool,
    pub(super) hidden_section_collapsed: bool,

    /// Stopped sessions inside groups are left out of the sidebar, for this run only.
    pub(super) hide_stopped_in_groups: bool,
    /// `session.hide_snoozed_with_stopped`: count snoozed Sessions as hidden too.
    pub(super) hide_snoozed_with_stopped: bool,
    /// Show only the sessions that need you, in their usual places.
    pub(super) needs_you_only: bool,
    /// The Statuses and Agents the Filter dialog keeps, for this run only.
    pub(super) sessions_filter: session_filter::SessionsFilter,
    pub(super) session_filter_dialog: Option<SessionFilterDialog>,
    /// The selected session the needs-you filter keeps listed after it stops needing you,
    /// until the selection leaves it.
    pub(super) needs_you_kept: Option<String>,
    /// The selected session the Filter dialog keeps listed after its picks no longer carry it,
    /// until the selection leaves it.
    pub(super) sessions_filter_kept: Option<String>,
    /// While stopped sessions are hidden, each group header's full count, keyed by path and
    /// profile, so the header can show `visible/total`.
    pub(super) group_totals: HashMap<(String, Option<String>), usize>,

    pub(super) trashed_section_collapsed: bool,
    /// The keys go to the suggestions list in the preview pane.
    pub(super) suggestions_focused: bool,
    /// Sessions whose undelivered first prompt was already announced.
    pub(super) prompt_failures_announced: std::collections::HashSet<String>,
    /// False until the first snapshot: failures it already carries are not announced.
    pub(super) prompt_failures_seeded: bool,
    /// Announced failures waiting for the tick path: session id and message.
    pub(super) prompt_failure_queue: Vec<(String, String)>,
    /// The suggested-sessions tip queues once the first suggestions snapshot loads.
    pub(super) suggested_sessions_tip_armed: bool,
    /// The prompt the "Prompt not delivered" dialog's Copy button puts on the clipboard.
    pub(super) undelivered_prompt: Option<String>,
    /// A suggestion to start again once its blocked Session, by id, is in Trash.
    pub(super) start_after_trash: Option<RetryAfterTrash>,
    pub(super) suggestions_feed: super::suggestions::SuggestionsFeed,

    /// Non-web links handed to the system opener until their exit status arrives.
    pub(super) opener_exits: Vec<(String, std::sync::mpsc::Receiver<std::process::ExitStatus>)>,
    pub(super) restart_cooldown_at: std::collections::HashMap<String, std::time::Instant>,

    pub(super) tool_configs: HashMap<String, crate::session::config::ToolSessionConfig>,
    /// Live mode's exit and leader, applied alongside the keymap.
    live_send_chords: live_send::LiveSendChords,
    pub(super) tool_hotkey_cache: Vec<(
        String,
        crossterm::event::KeyCode,
        crossterm::event::KeyModifiers,
    )>,
    pub(super) tool_picker_dialog: Option<super::dialogs::ToolPickerDialog>,
    pub(super) plugin_link_picker_dialog: Option<super::dialogs::PluginLinkPickerDialog>,

    pub(super) file_watch: std::sync::Arc<crate::file_watch::FileWatchService>,
    pub(super) disk_watch: DiskWatchState,
    pub(super) config_watch: ConfigWatchState,
    pub(super) watcher_config_refresh_count: std::sync::atomic::AtomicU64,
    pub(super) reload_failure_state: ReloadFailureState,
    pub(super) pending_watcher_theme: Option<String>,
}

/// The offer request for a creation waiting on the Daemon's answer.
pub(super) struct PendingExtensionOffer {
    pub(super) data: NewSessionData,
    pub(super) result:
        std::sync::mpsc::Receiver<Result<Option<crate::daemon::AgentExtensionOffer>, String>>,
}

/// The companion extension answer sent to the Daemon.
pub(super) struct PendingExtensionDecision {
    pub(super) result: std::sync::mpsc::Receiver<Result<(), String>>,
    pub(super) display_name: String,
    pub(super) is_update: bool,
    /// False when the user skipped, so only an install reports an outcome.
    pub(super) installed: bool,
    /// Creation waits for the answer so the first session sees the files.
    pub(super) data: NewSessionData,
}

/// A one-click start to repeat once the runtime accepts its blocked Session's Trash.
pub(super) struct RetryAfterTrash {
    pub(super) session_id: String,
    pub(super) key: (String, String),
    /// The runtime the Trash request went to.
    pub(super) epoch: String,
    /// The suggestions daemon and profile the retry was asked from.
    pub(super) origin: Option<crate::tui::suggestions::Origin>,
}
