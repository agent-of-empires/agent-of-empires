//! Reconciling an in-memory row against what peers wrote to disk.

use super::*;

impl Instance {
    /// Best-effort CLI reload; native launch uses the fallible store path.
    #[cfg(test)]
    pub(super) fn reconcile_from_disk(&mut self) {
        let Ok(storage) = crate::session::storage::Storage::new(
            &self.effective_profile(),
            self.resolve_file_watch(),
        ) else {
            tracing::warn!(target: "session.store",
                session = %self.id,
                "failed to open storage to reload disk state before launch; using in-memory value");
            return;
        };
        if let Err(error) = self.reconcile_from_store(&storage) {
            tracing::warn!(target: "session.store", session = %self.id, %error,
                "failed to reconcile session from disk");
        }
    }

    pub(crate) fn reconcile_from_store(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        let mut disk = storage
            .load()?
            .into_iter()
            .find(|row| row.id == self.id)
            .ok_or(LifecycleReservationError::Superseded)?;
        let preserve_errors = disk.lifecycle_generation <= self.lifecycle_generation;
        disk.source_profile = if self.source_profile == storage.storage().profile() {
            std::mem::take(&mut self.source_profile)
        } else {
            storage.storage().profile().to_owned()
        };
        // The poller and the repair window both describe the launch this row was
        // holding. A row the store now describes can run another one, so neither
        // crosses over: a poller for the launch the row gives up keeps reading
        // files this row no longer owns, and a window armed for it paces an
        // attempt this row never made.
        let preflight = self.terminal_destination_preflight;
        let prior = std::mem::replace(self, disk);
        let handoff = Handoff::decide(&prior.capture_poller, prior.held(), self.held());
        self.inherit_runtime(prior, preserve_errors);
        handoff.settle(&mut self.capture_poller);
        // Only the pre-flight's own reload keeps it; an adoption into the canonical row must not.
        self.terminal_destination_preflight = preflight;
        if preflight {
            // The store holds the Structured source; the pre-flight decides as the Terminal
            // launch will.
            self.view = View::Terminal;
            if self.terminal_rebind_pending {
                self.rebind_for_terminal_launch()?;
            }
        }
        Ok(())
    }

    /// Flush the previous pane's publication before its source is retired.
    pub(super) fn reconcile_sidecar_into_disk_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        if self.source_capture_backend() == Some(crate::agents::SessionCaptureBackend::Pi) {
            self.absorb_published_pi_session_in(storage);
            return Ok(());
        }
        // Any capture that reads the hook sidecar publishes into it; the backend
        // list that used to gate this is only part of that answer.
        if !self.capture_reads_hook_sidecar() {
            return Ok(());
        }
        let Some(observation) = super::execution::hook_session_observation(
            &self.id,
            self.active_execution.as_ref(),
            self.sandbox_launch.as_ref(),
            None,
        ) else {
            return Ok(());
        };
        let fresh = &observation.sid;
        if !self.recovers_launch_child(Some(fresh)) {
            return Ok(());
        }
        let binding = self.observed_binding(&observation);
        if Some(fresh) == self.agent_session_id.as_ref() && self.agent_session_binding == binding {
            return Ok(());
        }
        if self.is_capture_excluded(fresh, observation.source()) {
            return Ok(());
        }
        let baseline = self.conversation_state();
        let commit = super::sid_persist::persist_session_with_storage(
            storage,
            &self.id,
            &observation,
            &baseline,
        );
        match commit.outcome {
            SidWrite::Applied => {
                self.apply_conversation_observation(&observation);
                self.settle_recovered_fork();
                self.resume_probe_failed_sid = commit.failed_sid;
            }
            // Nothing was written in any of these arms: a peer wrote between
            // reconcile and CAS, a peer durably owns the sid, or the row pins
            // another conversation. Reloading converges on all three.
            SidWrite::Skipped | SidWrite::OwnershipConflict | SidWrite::PinnedForeign => {
                self.reconcile_from_store(storage)?;
            }
            SidWrite::Failed => {}
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn reconcile_sidecar_into_disk(&mut self) -> anyhow::Result<()> {
        let storage =
            crate::session::storage::Storage::new_unwatched(&self.effective_profile()).unwrap();
        self.reconcile_sidecar_into_disk_in(&storage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::test_helpers::*;

    use serial_test::serial;
    use tempfile::tempdir;

    fn seeded(profile: &str, inst: &Instance) -> crate::session::storage::Storage {
        seed_disk_for_sidecar_test(profile, inst);
        crate::session::storage::Storage::new_unwatched(profile).unwrap()
    }

    fn disk_row(storage: &crate::session::storage::Storage, id: &str) -> Instance {
        storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
    }

    #[test]
    #[serial]
    fn a_terminal_destination_pre_flight_keeps_its_view_and_rebind_across_a_reload() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "reconcile-preflight";
        let mut stored = Instance::new("destination", "/tmp/x");
        stored.source_profile = profile.to_string();
        stored.view = View::Structured;
        stored.agent_name = Some("codex".into());
        stored.terminal_rebind_pending = true;
        let storage = seeded(profile, &stored);

        let mut preflight = disk_row(&storage, &stored.id);
        preflight.terminal_destination_preflight = true;
        preflight.reconcile_from_store(&storage).unwrap();
        assert_eq!(preflight.view, View::Terminal);
        assert_eq!(preflight.tool, "codex");
        assert!(!preflight.terminal_rebind_pending);

        let mut ordinary = disk_row(&storage, &stored.id);
        ordinary.reconcile_from_store(&storage).unwrap();
        assert_eq!(ordinary.view, View::Structured);
        assert!(ordinary.terminal_rebind_pending);
    }

    #[test]
    #[serial]
    fn a_terminal_destination_pre_flight_without_a_rebind_keeps_its_view_across_a_reload() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "reconcile-preflight-plain";
        let mut stored = Instance::new("plain destination", "/tmp/x");
        stored.source_profile = profile.to_string();
        stored.view = View::Structured;
        let storage = seeded(profile, &stored);

        let mut preflight = disk_row(&storage, &stored.id);
        preflight.terminal_destination_preflight = true;
        preflight.reconcile_from_store(&storage).unwrap();
        assert_eq!(preflight.view, View::Terminal);
        assert_eq!(preflight.tool, stored.tool);
    }

    #[test]
    #[serial]
    fn reconcile_from_disk_picks_up_peer_writes() {
        type ReconcileCase = (&'static str, fn(&mut Instance), fn(&Instance));
        let cases: &[ReconcileCase] = &[
            (
                "peer persist",
                |row| row.agent_session_id = Some("new-sid".to_string()),
                |inst| assert_eq!(inst.agent_session_id.as_deref(), Some("new-sid")),
            ),
            (
                "peer clear",
                |row| row.agent_session_id = None,
                |inst| assert_eq!(inst.agent_session_id, None),
            ),
            (
                "peer resume intent",
                |row| row.resume_intent = ResumeIntent::Use("peer-pinned".to_string()),
                |inst| {
                    assert_eq!(
                        inst.resume_intent,
                        ResumeIntent::Use("peer-pinned".to_string())
                    )
                },
            ),
        ];
        for (label, peer_write, expect) in cases {
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());
            let profile = "reconcile-peer";
            let mut inst = Instance::new(label, "/tmp/x");
            inst.source_profile = profile.to_string();
            inst.agent_session_id = Some("old-sid".to_string());
            let storage = seeded(profile, &inst);
            storage
                .update(|rows, _| {
                    peer_write(&mut rows[0]);
                    Ok(())
                })
                .unwrap();

            inst.reconcile_from_disk();

            expect(&inst);
        }
    }

    /// Runtime-only (`#[serde(skip)]`) state is absent from the disk snapshot, so the reload has to
    /// carry it across from memory.
    #[test]
    #[serial]
    fn reconcile_from_disk_keeps_runtime_only_state() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "reconcile-runtime";
        let mut inst = Instance::new("runtime state", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.sandbox_info = Some(test_sandbox("ctr", None));
        seeded(profile, &inst);

        let now = std::time::Instant::now();
        inst.capture_poller.repair_mut().defer(now);
        inst.capture_poller.repair_mut().defer(now);
        assert!(!inst.capture_poller.repair().due(now));
        inst.identity_publisher_launched = true;
        inst.sandbox_info.as_mut().unwrap().before_start_env =
            vec![("GH_TOKEN".to_string(), "ghs_minted".to_string())];
        inst.ever_confirmed_present = true;
        let unknown_since = now - std::time::Duration::from_secs(5);
        inst.unknown_since = Some(unknown_since);
        inst.extra_args_delivered_turns = Some(vec!["fix".into()]);

        inst.reconcile_from_disk();

        assert!(
            !inst.capture_poller.repair().due(now),
            "poller backoff must survive"
        );
        assert!(inst.identity_publisher_launched);
        assert_eq!(
            inst.sandbox_info.as_ref().unwrap().before_start_env,
            vec![("GH_TOKEN".to_string(), "ghs_minted".to_string())]
        );
        assert!(inst.ever_confirmed_present);
        assert_eq!(inst.unknown_since, Some(unknown_since));
        assert_eq!(
            inst.extra_args_delivered_turns,
            Some(vec!["fix".to_string()])
        );
    }

    /// A workdir adopted from the live container must survive the post-hook reload over a stale
    /// persisted pin, but not carry onto a different container, by name or known id (#4806).
    #[test]
    #[serial]
    fn reconcile_from_disk_keeps_adopted_workdir_for_same_container() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "reconcile-workdir";
        let mut inst = Instance::new("workdir pin", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.sandbox_info = Some(test_sandbox("ctr", Some("/workspace/stale/wt")));
        seeded(profile, &inst);

        // Reuse backfills a missing id before adopting the live workdir.
        inst.adopt_container_workdir(Some("/workspace/live".to_string()));
        inst.sandbox_info.as_mut().unwrap().container_id = Some("backfilled".to_string());
        inst.reconcile_from_disk();
        assert_eq!(inst.container_workdir(), "/workspace/live");

        inst.adopt_container_workdir(Some("/workspace/live".to_string()));
        inst.sandbox_info.as_mut().unwrap().container_name = "recreated".to_string();
        inst.reconcile_from_disk();
        assert_eq!(inst.container_workdir(), "/workspace/stale/wt");

        inst.sandbox_info.as_mut().unwrap().container_id = Some("old-id".to_string());
        seeded(profile, &inst);
        inst.adopt_container_workdir(Some("/workspace/live".to_string()));
        inst.sandbox_info.as_mut().unwrap().container_id = Some("new-id".to_string());
        inst.reconcile_from_disk();
        assert_eq!(inst.container_workdir(), "/workspace/stale/wt");
    }

    #[test]
    #[serial]
    fn reconcile_sidecar_adopts_only_an_unclaimed_fresh_conversation() {
        struct Case {
            label: &'static str,
            tool: &'static str,
            intent: ResumeIntent,
            sidecar: Option<&'static str>,
            exclude_sidecar: bool,
            peer_sid: Option<&'static str>,
            want: &'static str,
        }
        let case = |label, tool, sidecar| Case {
            label,
            tool,
            intent: ResumeIntent::Default,
            sidecar,
            exclude_sidecar: false,
            peer_sid: None,
            want: "disk-sid",
        };
        let cases = [
            Case {
                want: SIDECAR_TEST_FRESH_UUID,
                ..case(
                    "claude adopts a fresh sidecar",
                    "claude",
                    Some(SIDECAR_TEST_FRESH_UUID),
                )
            },
            Case {
                want: "cursor-conversation-new",
                ..case(
                    "cursor adopts its published conversation",
                    "cursor",
                    Some("cursor-conversation-new"),
                )
            },
            case(
                "no identity sidecar backend",
                "opencode",
                Some(SIDECAR_TEST_FRESH_UUID),
            ),
            case("sidecar absent", "claude", None),
            Case {
                intent: ResumeIntent::Use("user-pinned".to_string()),
                ..case("user pin", "claude", Some(SIDECAR_TEST_FRESH_UUID))
            },
            Case {
                intent: ResumeIntent::Cleared,
                ..case("cleared intent", "claude", Some(SIDECAR_TEST_FRESH_UUID))
            },
            Case {
                exclude_sidecar: true,
                ..case(
                    "sid already excluded from capture",
                    "claude",
                    Some(SIDECAR_TEST_FRESH_UUID),
                )
            },
            Case {
                peer_sid: Some("peer-wrote-this"),
                want: "peer-wrote-this",
                ..case(
                    "CAS skip reloads the peer write",
                    "claude",
                    Some(SIDECAR_TEST_FRESH_UUID),
                )
            },
        ];
        for c in cases {
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());
            let profile = "sidecar-reconcile";
            let mut inst = Instance::new(c.label, "/tmp/x");
            inst.source_profile = profile.to_string();
            inst.tool = c.tool.to_string();
            inst.resume_intent = c.intent;
            inst.agent_session_id = Some("disk-sid".to_string());
            if c.exclude_sidecar {
                inst.retroactive_capture_excludes
                    .insert(ConversationBinding::unknown(SIDECAR_TEST_FRESH_UUID));
            }
            let storage = seeded(profile, &inst);
            if let Some(peer) = c.peer_sid {
                storage
                    .update(|rows, _| {
                        rows[0].agent_session_id = Some(peer.to_string());
                        Ok(())
                    })
                    .unwrap();
            }
            let dir = c.sidecar.map(|sid| write_sidecar(&inst.id, sid));

            inst.reconcile_sidecar_into_disk().unwrap();

            if let Some(dir) = dir {
                std::fs::remove_dir_all(&dir).ok();
            }
            assert_eq!(
                inst.agent_session_id.as_deref(),
                Some(c.want),
                "{}",
                c.label
            );
            assert_eq!(
                disk_row(&storage, &inst.id).agent_session_id.as_deref(),
                Some(c.want),
                "{}",
                c.label
            );
        }
    }

    #[test]
    #[serial]
    fn reconcile_sidecar_recovers_a_pending_fork_child_but_not_its_parent() {
        for (published, child) in [(SIDECAR_TEST_FRESH_UUID, true), (FORK_PARENT, false)] {
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());
            let profile = "sidecar-fork";
            let mut inst = Instance::new("fork", "/tmp/x");
            inst.source_profile = profile.to_string();
            inst.tool = "claude".to_string();
            inst.resume_intent = ResumeIntent::Fork {
                from: FORK_PARENT.to_string(),
            };
            let storage = seeded(profile, &inst);
            let dir = write_sidecar(&inst.id, published);

            inst.reconcile_sidecar_into_disk().unwrap();

            std::fs::remove_dir_all(&dir).ok();
            let disk = disk_row(&storage, &inst.id);
            for row in [&inst, &disk] {
                assert_eq!(row.resume_intent.is_default(), child, "{published}");
                assert_eq!(
                    row.agent_session_id.as_deref(),
                    child.then_some(published),
                    "{published}"
                );
            }
        }
    }

    const FORK_PARENT: &str = "018f47a6-7b80-7cc3-98a2-37b5f486b2a1";
}
