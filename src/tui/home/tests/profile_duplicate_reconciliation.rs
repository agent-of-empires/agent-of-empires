use super::*;

/// One session id present in `alpha` and `beta`, plus an optional valid
/// move journal claiming alpha -> beta (target published, target wins).
fn boot_ambiguous_state(with_journal: bool) -> (TempDir, AppDirGuard, String) {
    let temp = TempDir::new().unwrap();
    let guard = setup_test_home(&temp);
    let alpha = Storage::new_unwatched("alpha").unwrap();
    let mut inst = Instance::new("moved", "/repo/moved");
    inst.group_path = "work".to_string();
    let id = inst.id.clone();
    alpha
        .update(|i, g| {
            i.push(inst.clone());
            g.push(Group::new("work", "work"));
            Ok(())
        })
        .unwrap();
    let beta = Storage::new_unwatched("beta").unwrap();
    beta.update(|i, _| {
        let mut copy = inst.clone();
        copy.source_profile = "beta".to_string();
        i.push(copy);
        Ok(())
    })
    .unwrap();
    if with_journal {
        crate::session::record_move_journal(
            &crate::session::MoveJournalEntry {
                version: crate::session::MOVE_JOURNAL_VERSION,
                ids: vec![id.clone()],
                source_profile: "alpha".to_string(),
                target_profile: "beta".to_string(),
                source_sessions_path: alpha.sessions_path().to_path_buf(),
                target_sessions_path: beta.sessions_path().to_path_buf(),
                group_move_source_path: "work".to_string(),
                group_move_target_path: "moved".to_string(),
                group_move_subtree: false,
                target_hidden_groups: Vec::new(),
                created_at_epoch_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default(),
            },
            alpha.sessions_path(),
        )
        .unwrap();
    }
    (temp, guard, id)
}

#[test]
#[serial]
fn tui_never_repairs_move_journals_or_writes_profile_payloads() {
    let (_temp, _guard, id) = boot_ambiguous_state(true);
    let before = (payload_bytes("alpha"), payload_bytes("beta"));

    let view = HomeView::new_for_test(
        None,
        AvailableTools::with_tools(&["claude"]),
        crate::file_watch::FileWatchService::noop(),
    )
    .unwrap();

    assert!(view.instances.get(&id).is_none());
    assert_eq!(view.legacy_duplicate_reports.len(), 1);
    assert_eq!(
        Storage::new_unwatched("alpha")
            .unwrap()
            .load()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        Storage::new_unwatched("beta")
            .unwrap()
            .load()
            .unwrap()
            .len(),
        1
    );
    assert_eq!((payload_bytes("alpha"), payload_bytes("beta")), before);
}
