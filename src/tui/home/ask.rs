//! The one question the line above the status bar asks, answered with `+`, `-` or a click.

use super::*;
use crate::daemon::{ArchiveUnusedBody, ArchiveUnusedOutcome, NamespaceMutation};
use crate::session::config::UnusedSessions;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HomeAsk {
    ShareUsageCounts,
    /// The Sessions the list shows as unused.
    ArchiveUnused(Vec<String>),
    /// How many the user just archived by hand.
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

impl HomeAsk {
    pub(super) fn text(&self) -> AskText {
        let noun = |count| if count == 1 { "Session" } else { "Sessions" };
        match self {
            Self::ShareUsageCounts => AskText {
                question: "Share anonymous usage counts?".into(),
                short: "Usage counts?".into(),
                yes: "share",
                no: "no",
                remark: "counts only, never prompts or paths",
            },
            Self::ArchiveUnused(ids) => AskText {
                question: format!("{} unused {}:", ids.len(), noun(ids.len())),
                short: format!("{} unused:", ids.len()),
                yes: if ids.len() == 1 { "archive" } else { "archive all" },
                no: "don't mark these",
                remark: "archiving deletes nothing",
            },
            Self::ArchiveAutomatically(count) => AskText {
                question: format!("Archived {count} {}.", noun(*count)),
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

    /// Answers the question on screen, also when the list has changed since.
    pub(super) fn answer_home_ask(&mut self, yes: bool) {
        match self.asked.take() {
            Some(HomeAsk::ShareUsageCounts) => self.answer_telemetry_ask(yes),
            Some(HomeAsk::ArchiveUnused(ids)) if yes => self.archive_unused(ids),
            Some(HomeAsk::ArchiveUnused(_)) => self.save_unused_setting(UnusedSessions::Off),
            Some(HomeAsk::ArchiveAutomatically(_)) => {
                self.archived_unused = None;
                if yes {
                    self.save_unused_setting(UnusedSessions::MarkAndArchive);
                }
            }
            None => {}
        }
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

    fn archive_unused(&mut self, ids: Vec<String>) {
        if let Err(error) = self.submit_namespace_intent(
            NamespaceMutation::ArchiveUnused(ArchiveUnusedBody { ids }),
            NamespaceIntent::ArchiveUnused,
        ) {
            self.unused_not_archived(&error.to_string());
        }
    }

    pub(super) fn unused_not_archived(&mut self, cause: &str) {
        tracing::warn!(target: "tui.runtime_outcome", cause, "unused sessions not archived");
        self.info_dialog = Some(InfoDialog::new(
            "Nothing Archived",
            "The unused Sessions are still in the list. Try again in a moment.",
        ));
    }

    pub(super) fn unused_archived(&mut self, outcome: ArchiveUnusedOutcome) {
        for id in outcome.failed {
            let title = self
                .get_instance(&id)
                .map_or("A Session", |inst| &inst.title);
            self.record_runtime_message(format!(
                "{title} could not be archived and is still in the list. Try again in a moment."
            ));
        }
        match outcome.archived.len() {
            0 => {}
            count if outcome.automatic => {
                self.flash_status(format!("Archived {count} unused"));
            }
            count => self.archived_unused = Some(count),
        }
    }

    /// The Daemon reads this setting, so the change goes through it.
    fn save_unused_setting(&mut self, setting: UnusedSessions) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let saved = async {
                let daemon = crate::acp::client::locate_daemon().await?;
                let patch = serde_json::json!({ "session": { "unused_sessions": setting } });
                daemon.daemon_client()?.patch_settings(&patch).await?;
                anyhow::Ok(match setting {
                    UnusedSessions::Off => "Unused Sessions are no longer marked",
                    _ => "Unused Sessions are archived after 7 days",
                })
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
            Ok(done) => self.flash_status(done),
            Err(error) => {
                tracing::warn!(target: "tui.runtime_outcome", "unused sessions setting: {error:#}");
                self.info_dialog = Some(InfoDialog::new(
                    "Setting May Not Be Saved",
                    "AoE didn't confirm it. Check Unused Sessions in Settings, then try again.",
                ));
            }
        }
        true
    }
}
