//! Opening the dialogs the list view owns.

use super::*;

impl HomeView {
    pub fn show_welcome(&mut self) {
        tracing::info!(target: "tui.dialog", dialog = "welcome", "opening");
        // `aoe serve` refuses while the aoe.web plugin is disabled.
        let browser = cfg!(feature = "web") && !super::input::web_plugin_disabled();
        self.welcome_dialog = Some(WelcomeDialog::new(browser));
    }

    /// The browser handoff the welcome asked for, if any; the TUI runs it after it exits.
    pub fn take_browser_handoff(&mut self) -> Option<crate::tui::first_run::BrowserHandoff> {
        self.browser_handoff.take()
    }

    pub fn show_no_agents(&mut self) {
        tracing::info!(target: "tui.dialog", dialog = "no_agents", "opening");
        self.no_agents_dialog = Some(NoAgentsDialog::new());
    }

    /// Replace available tools (used after re-check from no-agents dialog).
    pub fn set_available_tools(&mut self, tools: AvailableTools) {
        tracing::debug!(target: "tui.home", count = tools.available_list().len(), "available tools refreshed");
        if let Some(dialog) = self.new_dialog.as_mut() {
            if dialog.refresh_available_tools(tools.clone()) {
                self.drop_creation_prompts();
            }
        }
        self.available_tools = tools;
    }

    /// Drops what the open form still waits on: it was asked for the agent as it was.
    fn drop_creation_prompts(&mut self) {
        let mut dropped = self.pending_extension_offer.take().is_some();
        dropped |= self.extension_install_dialog.take().is_some();
        dropped |= self.hooks_install_dialog.take().is_some();
        dropped |= self.volume_ignores_glob_dialog.take().is_some();
        self.pending_extension_install_data = None;
        self.pending_hooks_install_data = None;
        self.pending_volume_ignores_glob_data = None;
        // A prompt reopened by a failed creation holds that request, not this form's.
        if self.repo_trust_dialog.is_some() && self.pending_repo_trust_recovery.is_none() {
            self.cancel_repo_trust();
            dropped = true;
        }
        // A sent answer is still reported, but no longer starts the session.
        if let Some(pending) = self.pending_extension_decision.as_mut() {
            pending.stale = true;
        }
        if let Some(dialog) = self.new_dialog.as_mut().filter(|_| dropped) {
            dialog.interrupt_submit();
        }
    }

    pub fn show_changelog(&mut self, from_version: Option<String>) {
        tracing::info!(
            target: "tui.dialog",
            dialog = "changelog",
            from_version = ?from_version,
            "opening",
        );
        self.changelog_dialog = Some(ChangelogDialog::new(from_version));
    }

    /// Show the usage-count question as a line on Home; it never takes keys Home binds.
    pub fn ask_telemetry(&mut self) {
        tracing::info!(target: "tui.dialog", dialog = "telemetry_ask", "opening");
        self.telemetry_ask = true;
    }

    /// Show pending setting notices one at a time, oldest first. A key the schema lacks is
    /// skipped here and left in `state.toml`.
    pub fn show_setting_notices(&mut self, notices: Vec<crate::session::config::SettingNotice>) {
        self.setting_notices = notices
            .into_iter()
            .filter(|notice| setting_notice_text(notice).is_some())
            .collect();
        if !self.setting_notices.is_empty() {
            tracing::info!(target: "tui.dialog", dialog = "setting_notice", "opening");
        }
    }

    pub(super) fn current_setting_notice_text(&self) -> Option<String> {
        setting_notice_text(self.setting_notices.first()?)
    }

    pub(super) fn dismiss_setting_notice(&mut self) {
        if self.setting_notices.is_empty() {
            return;
        }
        self.setting_notice_dismiss = None;
        let key = self.setting_notices.remove(0).key;
        if let Err(error) = crate::session::config::update_app_state(|state| {
            state.setting_notices.retain(|notice| notice.key != key);
        }) {
            tracing::warn!(target: "tui.home", %key, %error, "could not clear a dismissed setting notice");
        }
    }

    /// Record the answer, unless Settings or the dashboard already gave one; the Daemon
    /// marks the question answered either way.
    pub(super) fn answer_telemetry_ask(&mut self, opt_in: bool) {
        self.drop_telemetry_ask_if_answered();
        if std::mem::take(&mut self.telemetry_ask) {
            crate::tui::telemetry::set_consent(opt_in);
        }
    }

    /// Settings and the dashboard can answer the question too, so stop asking once one has.
    pub(super) fn drop_telemetry_ask_if_answered(&mut self) {
        if self.telemetry_ask
            && crate::session::config::AppStateConfig::load()
                .is_ok_and(|state| state.has_responded_to_telemetry)
        {
            self.telemetry_ask = false;
        }
    }

    /// Show the profile picker for the profiles in the latest Daemon snapshot.
    pub(in crate::tui) fn show_profile_picker(&mut self) {
        use crate::tui::dialogs::{ProfileEntry, ProfilePickerDialog};
        let current_profile = self
            .active_profile
            .clone()
            .unwrap_or_else(|| "all".to_owned());
        let Some(snapshot) = self.session_feed.applied_snapshot() else {
            return;
        };
        let mut entries: Vec<ProfileEntry> = snapshot
            .contents
            .profiles
            .iter()
            .map(|profile| ProfileEntry {
                name: profile.name.clone(),
                session_count: snapshot
                    .contents
                    .sessions
                    .iter()
                    .filter(|row| row.profile == profile.name)
                    .count(),
                is_active: self.active_profile.as_deref() == Some(profile.name.as_str()),
            })
            .collect();
        entries.sort_by(|left, right| {
            (left.name == "default", &left.name).cmp(&(right.name == "default", &right.name))
        });
        if self.active_profile.is_some() {
            entries.insert(
                0,
                ProfileEntry {
                    name: "all".to_owned(),
                    session_count: entries.iter().map(|entry| entry.session_count).sum(),
                    is_active: false,
                },
            );
        }
        self.profile_picker_dialog = Some(ProfilePickerDialog::new(entries, &current_profile));
    }

    /// Show the group-by picker dialog seeded with the current mode.
    pub(in crate::tui) fn show_group_picker(&mut self) {
        self.group_picker_dialog = Some(GroupPickerDialog::new(
            self.group_by,
            self.sidebar_view_lock(),
            !self.session_feed.daemon_read_only(),
        ));
    }

    /// Why the Daemon refuses grouping and sort changes, as the pickers show it.
    pub(in crate::tui) fn sidebar_view_lock(&self) -> Option<&'static str> {
        if self.session_feed.daemon_read_only() {
            Some("This Daemon is read-only.")
        } else if self.session_feed.cityhall_mode() {
            Some("Managed by CityHall.")
        } else {
            None
        }
    }

    /// Ask for a new Group's name and the Sessions that move into it, offering the
    /// selected Session's profile with that Session checked.
    pub(in crate::tui) fn open_new_group_dialog(&mut self) {
        let selected = self
            .selected_session
            .as_deref()
            .and_then(|id| self.get_instance(id))
            .map(|inst| (inst.id.clone(), inst.source_profile.clone()));
        let profile = selected
            .as_ref()
            .map(|(_, profile)| profile.clone())
            .or_else(|| self.selected_group_profile.clone())
            .unwrap_or_else(|| self.config_profile());
        let cityhall = self.session_feed.cityhall_mode();
        let mut candidates: Vec<(String, String)> = self
            .instances()
            .filter(|inst| {
                inst.source_profile == profile
                    && !inst.is_trashed()
                    && !matches!(
                        inst.status,
                        crate::session::Status::Creating | crate::session::Status::Deleting
                    )
                    && (!cityhall || inst.is_structured())
            })
            .map(|inst| (inst.id.clone(), inst.title.clone()))
            .collect();
        candidates.sort_by_cached_key(|(_, title)| title.to_lowercase());
        let existing = self
            .group_trees
            .get(&profile)
            .map(|tree| tree.get_all_groups().into_iter().map(|g| g.path).collect())
            .unwrap_or_default();
        self.new_group_dialog = Some(crate::tui::dialogs::NewGroupDialog::new(
            profile,
            candidates,
            existing,
            selected.as_ref().map(|(id, _)| id.as_str()),
        ));
    }

    /// Open the saved-project picker that starts a new session pre-filled with
    /// the chosen project's path. Opens the add-project form when none exist.
    pub(in crate::tui) fn open_project_session_picker(&mut self) {
        if self.pick_profile_if_missing() {
            return;
        }
        let profile = self.config_profile();
        match crate::session::projects::load_merged(&profile) {
            Ok(projects) if projects.is_empty() => {
                self.projects_dialog =
                    Some(ProjectsDialog::new_adding(&profile).with_tools(&self.dialog_tools()));
            }
            Ok(projects) => {
                self.project_session_picker_dialog =
                    Some(ProjectSessionPickerDialog::new(projects));
            }
            Err(e) => {
                self.info_dialog = Some(InfoDialog::new(
                    "Projects Failed",
                    &format!("Failed to load projects: {e}"),
                ));
            }
        }
    }

    /// Show the sort-order picker dialog seeded with the current order.
    pub(in crate::tui) fn show_sort_picker(&mut self) {
        self.sort_picker_dialog = Some(SortPickerDialog::new(
            self.sort_order,
            self.sidebar_view_lock(),
        ));
    }

    /// Open the attach-a-project picker for the selected session (#3103).
    ///
    /// Offers registered projects minus the ones the session already has, which
    /// is the same rejection `session::attach_project` would apply anyway;
    /// filtering here means the user is not offered a choice that can only fail.
    pub(in crate::tui) fn open_add_project_for_selected(&mut self) {
        let Some(id) = self.selected_session.clone() else {
            return;
        };
        // Same lifecycle gate every sibling mutator applies. A row mid-create or
        // mid-delete must not gain a worktree, and a trashed or archived row's
        // agent is deliberately stopped, so attaching there would create a
        // worktree nothing is going to read. `for_session` offers the row
        // unconditionally, so the refusal has to live here.
        let shelved = self.get_instance(&id).and_then(|inst| {
            if inst.scratch {
                Some((
                    "Scratch Session",
                    "This is a scratch session, which has no repo to attach to. Create a session on the repo instead.",
                ))
            } else if matches!(
                inst.status,
                crate::session::Status::Deleting | crate::session::Status::Creating
            ) {
                Some((
                    "Session Busy",
                    "This session is still being created or is being deleted; wait for it to settle before attaching a project.",
                ))
            } else if inst.status.blocks_worktree_edit() {
                // The status gate mirrors the daemon’s in-flight-turn refusal.
                Some((
                    "Agent Working",
                    "This session's agent is mid-turn and attaching restarts it. Wait for the turn to finish, or stop the session first.",
                ))
            } else if inst.is_trashed() {
                Some((
                    "Session in Trash",
                    "This session is in the trash. Restore it before attaching a project.",
                ))
            } else if inst.is_archived() {
                Some((
                    "Session Archived",
                    "This session is archived and its agent stays stopped. Unarchive it before attaching a project.",
                ))
            } else {
                None
            }
        });
        if let Some((dialog_title, body)) = shelved {
            self.info_dialog = Some(InfoDialog::new(dialog_title, body));
            return;
        }

        let Some((title, taken, profile)) = self.get_instance(&id).map(|inst| {
            let mut taken: Vec<String> = inst
                .all_repos()
                .iter()
                .map(|r| r.main_repo_path.clone())
                .collect();
            if let Some(wt) = inst.worktree_info.as_ref() {
                taken.push(wt.main_repo_path.clone());
            }
            taken.push(inst.project_path.clone());
            (
                inst.title.clone(),
                taken
                    .iter()
                    .map(crate::session::projects::canonical_key)
                    .collect::<Vec<_>>(),
                // The session's own profile, not the view's filter: a session
                // belongs to one profile and its registry is that profile's.
                inst.source_profile.clone(),
            )
        }) else {
            return;
        };

        let options: Vec<crate::session::Project> = crate::session::projects::load_merged(&profile)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !taken.contains(&crate::session::projects::canonical_key(&p.path)))
            .collect();

        self.attach_project_dialog = Some(AttachProjectDialog::new(id, title, options));
    }

    /// Dispatch the attach for a picked project and say that it started.
    ///
    /// The work runs on `attach_project_poller`, so this returns immediately and
    /// the outcome replaces this dialog in `apply_attach_project_results`. A
    /// refusal that could be decided synchronously is reported as such.
    pub(in crate::tui) fn finish_add_project(
        &mut self,
        id: &str,
        project: &crate::session::Project,
    ) {
        self.info_dialog = Some(
            match self.add_project_to_session(id, std::path::Path::new(&project.path)) {
                Ok(()) => InfoDialog::new(
                    "Attaching Project",
                    &format!(
                        "Attaching '{}'. Creating the worktree can take a moment; this dialog \
                     updates when it finishes.",
                        project.name,
                    ),
                ),
                Err(e) => InfoDialog::new("Could Not Attach Project", &format!("{e:#}")),
            },
        );
    }
}

fn setting_notice_text(notice: &crate::session::config::SettingNotice) -> Option<String> {
    use crate::session::config::settings_schema::{
        descriptor, settings_page, tui_page_for_descriptor, WidgetKind,
    };
    if notice.key == crate::session::config::SettingNotice::SESSION_OPENING {
        // Two rows of 80 columns is all a notice gets.
        return Some(format!(
            "From {} Enter or a click opens live mode, Tab opens tmux, a click outside leaves. \
             Swap keys: activate, activate-alt in the global [keybinds].",
            notice.version,
        ));
    }
    let (section, field) = notice.key.split_once('.')?;
    let descriptor = descriptor(section, field)?;
    if notice.from == crate::acp::agent_registry::RETIRED_BUNDLED_AGENT {
        return Some(format!(
            "The retired agent {} was replaced by {} in {} ({}). Pick another agent in Settings, {}.",
            notice.from, notice.to, notice.key, notice.version, descriptor.category
        ));
    }
    let shown = |value: &str| match &descriptor.widget {
        WidgetKind::Select { options } => options
            .iter()
            .find(|option| option.value == value)
            .map_or(value, |option| option.label.as_str())
            .to_string(),
        _ => value.to_string(),
    };
    let page = tui_page_for_descriptor(descriptor)
        .and_then(settings_page)
        .map_or(descriptor.category.as_str(), |page| page.label);
    Some(format!(
        "{} ({}) changed from {} to {} in {}. Reset in Settings > {page}.",
        descriptor.label,
        notice.key,
        shown(&notice.from),
        shown(&notice.to),
        notice.version,
    ))
}
