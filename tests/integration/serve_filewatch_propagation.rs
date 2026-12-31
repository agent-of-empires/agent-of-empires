//! A `Storage::update` in another process reaches a subscriber through the
//! kernel watcher.

use std::sync::Arc;
use std::time::Duration;

use crate::common::set_temp_home;
use agent_of_empires::file_watch::{EventSource, FileMatcher, FileWatchService, WatchSpec};
use agent_of_empires::session::{Instance, Storage};
use serial_test::serial;
use tempfile::TempDir;
use tokio::time::timeout;

const KERNEL_WAIT: Duration = Duration::from_millis(2_500);

/// `Storage::update` propagates a peer-process write through the kernel
/// path even when the in-process Local fast path is unavailable (noop).
/// Simulates the cross-process path: the writer holds a noop service so
/// `notify_local_change` is silent; the reader holds a live service whose
/// kernel watcher picks up the rename.
#[tokio::test]
#[serial]
async fn cross_process_kernel_path_delivers_when_local_is_noop() {
    let temp = TempDir::new().unwrap();
    let _home = set_temp_home(temp.path());

    let writer_storage = Storage::new_unwatched("xproc-test").expect("writer");
    writer_storage
        .update(|i, _g| {
            *i = vec![Instance::new("seed", "/tmp/seed")];
            Ok(())
        })
        .expect("seed");

    let profile_dir = agent_of_empires::session::get_profile_dir_path("xproc-test").expect("dir");
    let sessions_path = profile_dir.join("sessions.json");
    let groups_path = profile_dir.join("groups.json");

    let reader_svc: Arc<FileWatchService> =
        agent_of_empires::file_watch::test_support::new_filewatch().expect("reader init");
    let (mut rx, _h) = reader_svc
        .subscribe_channel(
            WatchSpec {
                dir: profile_dir,
                matcher: FileMatcher::AnyOf(vec![sessions_path, groups_path]),
                debounce: Some(Duration::from_millis(75)),
            },
            16,
        )
        .expect("subscribe");

    writer_storage
        .update(|i, _g| {
            i.push(Instance::new("peer", "/tmp/peer"));
            Ok(())
        })
        .expect("peer write");

    let ev = timeout(KERNEL_WAIT, rx.recv())
        .await
        .expect("kernel event arrives within budget")
        .expect("channel open");
    assert!(
        ev.path.file_name().is_some_and(|n| n == "sessions.json"),
        "expected sessions.json event, got {:?}",
        ev.path
    );
    assert_eq!(
        ev.source,
        EventSource::Kernel,
        "writer with noop service cannot reach the Local fast path; cross-process delivery must arrive via the kernel watcher"
    );
}
