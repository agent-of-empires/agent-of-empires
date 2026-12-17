//! `HomeView` file-watch wiring tests against a live `FileWatchService`.

#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serial_test::serial;
use tempfile::TempDir;

use super::tests::live_send_state;
use super::watchers::ConfigWatchKey;
use super::HomeView;
use crate::file_watch::FileWatchService;
use crate::session::test_support::{isolate_home, HomeGuard};
use crate::session::{Instance, Storage};

struct Env {
    view: HomeView,
    live: Arc<FileWatchService>,
    _temp: TempDir,
    _home: HomeGuard,
}

/// Isolated home with `seed_dirs` created, and a live-watch view on `profile`.
fn env(profile: &str, seed_dirs: &[&str]) -> Env {
    let temp = TempDir::new().expect("tempdir");
    let _home = isolate_home(temp.path());
    let live = FileWatchService::new().expect("live svc");
    for dir in seed_dirs {
        crate::session::get_profile_dir(dir).expect("seed dir");
    }
    crate::session::get_profile_dir(profile).expect("fixture profile");
    let view = HomeView::new(
        Some(profile.to_string()),
        crate::tmux::AvailableTools::with_tools(&["claude"]),
        live.clone(),
    )
    .expect("HomeView::new");
    Env {
        view,
        live,
        _temp: temp,
        _home,
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn has_config_watch(view: &HomeView, profile: &str) -> bool {
    view.config_watch
        .handles
        .contains_key(&ConfigWatchKey::profile(profile))
}

/// Dropping a profile from either rewire removes its entry, and re-adding a config watch
/// reuses the subscription slot instead of leaking or double-subscribing.
#[tokio::test]
#[serial]
async fn rewire_drops_removed_profiles_without_leaking_subscriptions() {
    let mut e = env("hv-keep", &["hv-keep", "hv-drop"]);
    e.view
        .rewire_disk_subscriptions(&names(&["hv-keep", "hv-drop"]));
    assert!(e.view.disk_watch.handles.contains_key("hv-drop"));
    e.view.rewire_disk_subscriptions(&names(&["hv-keep"]));
    let keys: Vec<_> = e.view.disk_watch.handles.keys().collect();
    assert_eq!(keys, ["hv-keep"]);

    e.view.rewire_config_subscriptions(&names(&["hv-drop"]));
    let baseline = e.live.subscriber_count();
    assert!(has_config_watch(&e.view, "hv-drop"));
    e.view.rewire_config_subscriptions(&[]);
    assert!(!has_config_watch(&e.view, "hv-drop"));
    e.view.rewire_config_subscriptions(&names(&["hv-drop"]));
    assert!(has_config_watch(&e.view, "hv-drop"));
    assert_eq!(e.live.subscriber_count(), baseline);
}

/// Rewires resolve profile dirs without creating them, in both the invalidation pass and install loop.
#[tokio::test]
#[serial]
async fn rewire_never_resurrects_missing_profile_dirs() {
    let mut e = env("ghost", &["ghost"]);
    let ghost_dir = crate::session::get_profile_dir_path("ghost").unwrap();
    e.view.rewire_config_subscriptions(&names(&["ghost"]));
    assert!(has_config_watch(&e.view, "ghost"));
    std::fs::remove_dir_all(&ghost_dir).expect("delete profile dir");
    e.view.rewire_config_subscriptions(&[]);
    assert!(!ghost_dir.exists());

    // A stale snapshot listing a deleted profile is skipped by both install loops.
    let stale = "stale-deleted";
    let stale_dir = crate::session::get_profile_dir_path(stale).unwrap();
    crate::session::get_profile_dir("active").unwrap();
    e.view
        .rewire_config_subscriptions(&names(&["active", stale]));
    e.view.rewire_disk_subscriptions(&names(&["active", stale]));
    assert!(!stale_dir.exists());
    assert!(!has_config_watch(&e.view, stale));
    assert!(has_config_watch(&e.view, "active"));
    assert!(!e.view.disk_watch.handles.contains_key(stale));
    assert!(e.view.disk_watch.handles.contains_key("active"));
}

#[tokio::test]
#[serial]
async fn reload_failure_dialog_waits_until_live_send_exits() {
    let mut e = env("live-failure", &[]);
    let view = &mut e.view;
    view.live_send = Some(live_send_state("active", "active", "aoe_test_live_failure"));
    view.reload_failure_state
        .record_config(&Err(anyhow::anyhow!("config unreadable")));

    assert!(!view.try_present_reload_failure_dialog());
    assert!(view.info_dialog.is_none());
    assert!(view.reload_failure_state.has_unacknowledged_failure());

    view.live_send = None;
    assert!(view.try_present_reload_failure_dialog());
    assert_eq!(
        view.info_dialog.as_ref().map(|dialog| dialog.title()),
        Some("Reload Failed")
    );
}

/// A peer that deletes and recreates the active profile between two snapshots
/// leaves the held store bound to the old directory. Either projection path must
/// read the replacement and watch it.
#[tokio::test]
#[serial]
async fn projection_rebinds_a_profile_recreated_between_snapshots() {
    for refresh_metadata in [true, false] {
        let mut e = env("recycled", &[]);
        let snapshot = super::tests::fixture_snapshot(Vec::new(), "recycled", "test", 0);
        e.view
            .apply_canonical_projection(&snapshot, true)
            .expect("first projection");

        let dir = crate::session::get_profile_dir_path("recycled").unwrap();
        std::fs::remove_dir_all(&dir).expect("remove profile");
        std::fs::create_dir_all(&dir).expect("recreate profile");
        std::fs::write(dir.join("sessions.json"), "not json").expect("corrupt replacement");
        assert!(
            e.view
                .apply_canonical_projection(&snapshot, refresh_metadata)
                .is_err(),
            "refresh_metadata={refresh_metadata}: replacement rows must be read"
        );
        std::fs::remove_file(dir.join("sessions.json")).expect("repair replacement");
        e.view
            .apply_canonical_projection(&snapshot, refresh_metadata)
            .expect("projection after the profile was recreated");

        e.view.disk_watch.dirty.store(false, Ordering::Release);
        Storage::new("recycled", e.live.clone())
            .expect("writer")
            .update(|i, _g| {
                *i = vec![Instance::new("peer-write", "/tmp/peer")];
                Ok(())
            })
            .expect("peer write");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !e.view.disk_watch.dirty.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "refresh_metadata={refresh_metadata}: replacement must be watched"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}
