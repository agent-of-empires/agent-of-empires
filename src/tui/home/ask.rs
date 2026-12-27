//! The question in the line above the status bar, answered with `+`, `-` or a click.

use super::*;
use crate::daemon::{ArchiveUnusedBody, ArchiveUnusedOutcome, NamespaceMutation};
use crate::session::config::UnusedSessions;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HomeAsk {
    ShareUsageCounts,
    /// The Sessions the list shows as unused.
    ArchiveUnused(Vec<String>),
    /// How many the user just archived.
    ArchiveAutomatically(usize),
}

pub(super) struct AskText {
    pub(super) question: String,
    /// Replaces the question in a narrow row, so both answers stay visible.
    pub(super) short: String,
    pub(super) yes: &'static str,
    pub(super) no: &'static str,
    pub(super) remark: &'static str,
}

fn count_sessions(count: usize) -> String {
    format!("{count} {}", if count == 1 { "Session" } else { "Sessions" })
}

impl HomeAsk {
    pub(super) fn text(&self) -> AskText {
        match self {
            Self::ShareUsageCounts => AskText {
                question: "Share anonymous usage counts?".into(),
                short: "Usage counts?".into(),
                yes: "share",
                no: "no",
                remark: "counts only, never prompts or paths",
            },
            Self::ArchiveUnused(ids) => AskText {
                question: format!("{} unused:", count_sessions(ids.len())),
                short: format!("{} unused:", ids.len()),
                yes: "archive",
                no: "don't mark these",
                remark: "archiving deletes nothing",
            },
            Self::ArchiveAutomatically(count) => AskText {
                question: format!("Archived {}.", count_sessions(*count)),
                short: "Archived.".into(),
                yes: "archive automatically",
                no: "no",
                remark: "each one after 7 unused days",
            },
        }
    }
}

impl HomeView {
    pub(super) fn home_ask(&self) -> Option<HomeAsk> {
        if self.telemetry_ask {
            return Some(HomeAsk::ShareUsageCounts);
        }
        if let Some(count) = self.archived_unused {
            return Some(HomeAsk::ArchiveAutomatically(count));
        }
        let archiving = matches!(
            self.pending_namespace_intent,
            Some(NamespaceIntent::ArchiveUnused)
        );
        // CityHall refuses archiving them in one go.
        if archiving || self.session_feed.cityhall_mode() {
            return None;
        }
        let ids = self.unused_ids();
        (!ids.is_empty()).then_some(HomeAsk::ArchiveUnused(ids))
    }

    pub(super) fn answer_home_ask(&mut self, yes: bool) {
        match self.home_ask() {
            Some(HomeAsk::ShareUsageCounts) => self.answer_telemetry_ask(yes),
            Some(HomeAsk::ArchiveUnused(ids)) => self.confirm_unused(ids, yes),
            Some(HomeAsk::ArchiveAutomatically(_)) => {
                self.archived_unused = None;
                if yes {
                    self.save_unused_setting(UnusedSessions::MarkAndArchive);
                }
            }
            None => {}
        }
    }

    /// Both answers are confirmed first, so a key held down can't give one of them.
    fn confirm_unused(&mut self, ids: Vec<String>, archive: bool) {
        let dialog = if archive {
            let sessions = count_sessions(ids.len());
            let message =
                format!("Archive {sessions}? Nothing is deleted, and Unarchive brings them back.");
            // Pin the set the count describes: it can change while the dialog is open.
            self.pending_archive_group_ids = Some(ids);
            ConfirmDialog::new("Archive Unused Sessions", &message, "archive_unused")
        } else {
            ConfirmDialog::new(
                "Stop Marking Unused Sessions",
                "Stop marking them? That stops automatic archiving too. Settings can undo it.",
                "stop_marking_unused",
            )
        };
        self.confirm_dialog = Some(dialog.neutral());
    }

    pub(super) fn is_marked_unused(&self, id: &str) -> bool {
        self.session_feed
            .applied_session(id)
            .is_some_and(|row| row.unused_since.is_some())
    }

    /// The marked Sessions of the profiles on screen, without those a filter hides.
    fn unused_ids(&self) -> Vec<String> {
        let Some(snapshot) = self.session_feed.applied_snapshot() else {
            return Vec::new();
        };
        let profile = self.active_profile.as_ref();
        let listed = |id: &str| {
            let inst = self.get_instance(id);
            inst.is_some_and(|inst| !self.hidden_by_filter(inst))
        };
        let rows = snapshot.contents.sessions.iter();
        rows.filter(|row| row.unused_since.is_some() && profile.is_none_or(|p| *p == row.profile))
            .filter(|row| listed(&row.id))
            .map(|row| row.id.clone())
            .collect()
    }

    pub(super) fn archive_unused(&mut self) -> anyhow::Result<()> {
        let ids = self.pending_archive_group_ids.take().unwrap_or_default();
        self.submit_namespace_intent(
            NamespaceMutation::ArchiveUnused(ArchiveUnusedBody { ids }),
            NamespaceIntent::ArchiveUnused,
        )
    }

    pub(super) fn unused_archived(&mut self, outcome: ArchiveUnusedOutcome) {
        if !outcome.failed.is_empty() {
            let sessions = count_sessions(outcome.failed.len());
            self.record_runtime_message(format!(
                "{sessions} may not be archived. Check the list, then try again."
            ));
        }
        match outcome.archived.len() {
            0 => {}
            count if outcome.automatic => {
                self.flash_status(format!("Archived {}", count_sessions(count)));
            }
            count => self.archived_unused = Some(count),
        }
    }

    /// The Daemon reads this setting, so the change goes through it.
    pub(super) fn save_unused_setting(&mut self, setting: UnusedSessions) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let saved = async {
                let daemon = crate::acp::client::locate_daemon().await?;
                let patch = serde_json::json!({ "session": { "unused_sessions": setting } });
                daemon.daemon_client()?.patch_settings(&patch).await?;
                anyhow::Ok(setting)
            };
            let _ = tx.send(saved.await);
        });
        self.unused_setting_save = Some(rx);
    }

    pub(super) fn poll_unused_setting(&mut self) -> bool {
        let Some(Ok(saved)) = self.unused_setting_save.as_mut().map(|rx| rx.try_recv()) else {
            return false;
        };
        self.unused_setting_save = None;
        match saved {
            Ok(setting) => {
                if let Some(view) = &mut self.settings_view {
                    view.unused_sessions_saved(setting);
                }
                self.flash_status(match setting {
                    UnusedSessions::Mark => "Unused Sessions are marked after 3 days",
                    UnusedSessions::MarkAndArchive => "Unused Sessions are archived after 7 days",
                    UnusedSessions::Off => "Unused Sessions are no longer marked",
                });
            }
            Err(error) => {
                tracing::warn!(target: "tui.runtime_outcome", "unused sessions setting: {error:#}");
                let message = "AoE didn't confirm the change to Unused Sessions. Try again.";
                match &mut self.settings_view {
                    Some(view) => {
                        view.success_message = None;
                        view.error_message = Some(message.into());
                    }
                    None => {
                        self.info_dialog =
                            Some(InfoDialog::new("Setting May Not Be Saved", message));
                    }
                }
            }
        }
        true
    }
}
