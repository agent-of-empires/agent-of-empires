use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use super::*;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("snapshot made no progress")
}

fn frame(content: &str) -> WorkResult {
    (
        Ok(WindowCapture {
            content: content.into(),
            wrapped: vec![0],
            ..Default::default()
        }),
        Some("%7".into()),
    )
}

fn held(
    work: impl FnOnce() -> WorkResult + Send + 'static,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    impl FnOnce() -> WorkResult + Send + 'static,
) {
    let (entered, entry) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    (entry, release, move || {
        let _ = entered.send(());
        released.recv_timeout(Duration::from_secs(10)).unwrap();
        work()
    })
}

fn receipt() -> Arc<LegacyToolObservation> {
    Arc::new(LegacyToolObservation {
        identity: crate::session::LegacyToolIdentity {
            session_id: "$1".into(),
            pane_id: "%0".into(),
            pane_pid: Some(12),
        },
        server: Arc::new(crate::session::TmuxServerIdentity {
            socket: "/test/socket".into(),
            pid: 10,
            birth: crate::process::ProcessBirthIdentity {
                boot_id: "boot".into(),
                start_id: "start".into(),
            },
        }),
    })
}

fn key() -> Key {
    Key::new(&"live-session".into(), 50, Some(&receipt()), true).unwrap()
}

fn observation(key: &mut Key) -> &mut LegacyToolObservation {
    Arc::make_mut(&mut key.target)
}

#[tokio::test]
async fn overlapping_equal_requests_share_one_work_and_never_reuse_completed_snapshot() {
    let registry = Captures::default();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let (entry, release, work) = held(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        frame("before\n")
    });
    let mut first = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let mut second = Box::pin(registry.run(None, Some(key()), || panic!("duplicate work")));
    assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
    release.send(()).unwrap();
    let first = bounded(first).await.unwrap();
    let second = bounded(second).await.unwrap();
    let first = first.result.unwrap();
    assert!(Arc::ptr_eq(&first, &second.result.unwrap()));
    assert_eq!(first.content, "before\n");
    assert_eq!(first.wrapped, [0]);
    assert_eq!(second.pane0.as_deref(), Some("%7"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let next = registry
        .run(None, Some(key()), || frame("after\n"))
        .await
        .unwrap();
    assert_eq!(next.result.unwrap().content, "after\n");
    assert!(registry.state.lock().unwrap().flights.is_empty());
}

#[tokio::test]
async fn late_viewer_starts_fresh_work_before_completed_initializer_is_repolled() {
    #[derive(Default)]
    struct JoinWake(tokio::sync::Notify);

    impl Wake for JoinWake {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    for panics in [false, true] {
        let registry = Captures::default();
        let (entry, release, work) = held(move || {
            assert!(!panics, "capture panic");
            frame("original")
        });
        let mut first = Box::pin(registry.run(None, Some(key()), work));
        let completion = Arc::new(JoinWake::default());
        let waker = Waker::from(completion.clone());
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        bounded(entry).await.unwrap();
        let mut waiter = Box::pin(registry.run(None, Some(key()), || panic!("duplicate")));
        assert!(matches!(futures_util::poll!(&mut waiter), Poll::Pending));
        release.send(()).unwrap();
        // The join handle has completed, but `first` has not published to the OnceCell.
        bounded(completion.0.notified()).await;
        let late = bounded(registry.run(None, Some(key()), || frame("fresh"))).await;
        assert_eq!(late.unwrap().result.unwrap().content, "fresh");
        let first = bounded(first).await;
        let waiter = bounded(waiter).await;
        if panics {
            let first = first.err().unwrap();
            assert!(first.is_panic());
            assert!(Arc::ptr_eq(&first, &waiter.err().unwrap()));
        } else {
            let first = first.unwrap().result.unwrap();
            assert_eq!(first.content, "original");
            assert!(Arc::ptr_eq(&first, &waiter.unwrap().result.unwrap()));
        }
    }
}

#[tokio::test]
async fn observed_snapshot_cannot_join_a_capture_that_predates_consumed_output() {
    let registry = Captures::default();
    let old_cells = frame("before");
    let (entry, release, work) = held(move || old_cells);
    let mut old = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
    bounded(entry).await.unwrap();
    let (output, mut observer) = tokio::sync::watch::channel(0_u64);
    output.send(1).unwrap();
    observer.borrow_and_update();
    let receipt = receipt();
    let observed = Key::new(&"live-session".into(), 50, Some(&receipt), false);
    let fresh = bounded(registry.run(None, observed, || frame("after")))
        .await
        .unwrap()
        .result
        .unwrap();
    assert_eq!(fresh.content, "after");
    #[cfg(unix)]
    assert!(!super::super::capture_remains_dirty(
        &super::super::CaptureOutcome::Frame(fresh),
        Some(&observer),
    ));
    release.send(()).unwrap();
    assert_eq!(
        bounded(old).await.unwrap().result.unwrap().content,
        "before"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn snapshot_sharing_uses_complete_observation_not_just_a_stream_handle() {
    for (has_observer, count, share) in [
        (false, None, true),
        (false, Some(1), true),
        (true, Some(2), true),
        (true, None, false),
        (true, Some(1), false),
    ] {
        let registry = Captures::default();
        let (entry, release, work) = held(|| frame("old"));
        let mut old = Box::pin(registry.run(None, Some(key()), work));
        assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
        bounded(entry).await.unwrap();
        let panes = super::super::PaneProbeState {
            current_count: count,
            ..Default::default()
        };
        let eligible = panes.snapshot_share_eligible(has_observer);
        assert_eq!(eligible, share);
        let selected = Key::new(&"live-session".into(), 50, Some(&receipt()), eligible);
        let mut next = Box::pin(registry.run(None, selected, || frame("fresh")));
        if share {
            assert!(matches!(futures_util::poll!(&mut next), Poll::Pending));
            release.send(()).unwrap();
            bounded(old).await.unwrap();
            assert_eq!(bounded(next).await.unwrap().result.unwrap().content, "old");
        } else {
            assert_eq!(
                bounded(next).await.unwrap().result.unwrap().content,
                "fresh"
            );
            release.send(()).unwrap();
            bounded(old).await.unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_probed_window_change_bars_captures_admitted_before_it() {
    use super::super::{parse_pane_probe, PaneLookup, PaneProbeState};

    let probe = |text| PaneLookup::Found(parse_pane_probe(text).unwrap());
    for (next, joins) in [
        ("0 %1 80 24 5", true),
        ("0 %1 80 24 5\n1 %2 80 24 5", false),
        ("0 %1 81 24 5", false),
        ("0 %1 80 24 0", false),
    ] {
        let registry = Captures::default();
        let mut panes = PaneProbeState::default();
        let mut not_before = None;
        panes.record(&probe("0 %1 80 24 5"), &mut not_before);
        let (entry, release, work) = held(|| frame("before"));
        let mut old = Box::pin(registry.run(None, Some(key()), work));
        assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
        bounded(entry).await.unwrap();

        assert_eq!(panes.record(&probe(next), &mut not_before), !joins);
        let mut viewer = Box::pin(registry.run(not_before, Some(key()), || frame("after")));
        if joins {
            assert!(matches!(futures_util::poll!(&mut viewer), Poll::Pending));
            release.send(()).unwrap();
            bounded(old).await.unwrap();
            assert_eq!(
                bounded(viewer).await.unwrap().result.unwrap().content,
                "before"
            );
        } else {
            assert_eq!(
                bounded(viewer).await.unwrap().result.unwrap().content,
                "after"
            );
            release.send(()).unwrap();
            bounded(old).await.unwrap();
        }
    }
}

#[tokio::test]
async fn viewer_completion_floor_skips_old_flights_and_finds_newer_equal_flights() {
    let registry = Captures::default();
    let (entry, release_old, work) = held(|| frame("old A"));
    let mut old = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
    bounded(entry).await.unwrap();
    // B cannot join A: its previous sample completed after A's admission.
    let previous_completion = Instant::now();
    let newer = bounded(registry.run(Some(previous_completion), Some(key()), || frame("new B")))
        .await
        .unwrap();
    assert_eq!(newer.result.unwrap().content, "new B");
    let b_completion = Instant::now();
    // A is still held. B's next request must start a new equal-key flight.
    let (entry, release_new, work) = held(|| frame("next B"));
    let mut next = Box::pin(registry.run(Some(b_completion), Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut next), Poll::Pending));
    bounded(entry).await.unwrap();
    // Search past A to find the newer eligible flight instead of duplicating it.
    let mut waiter =
        Box::pin(registry.run(Some(b_completion), Some(key()), || panic!("duplicate")));
    assert!(matches!(futures_util::poll!(&mut waiter), Poll::Pending));
    release_new.send(()).unwrap();
    let next = bounded(next).await.unwrap().result.unwrap();
    assert_eq!(next.content, "next B");
    assert!(Arc::ptr_eq(
        &next,
        &bounded(waiter).await.unwrap().result.unwrap()
    ));
    release_old.send(()).unwrap();
    assert_eq!(bounded(old).await.unwrap().result.unwrap().content, "old A");
}

#[tokio::test]
async fn invalidation_replaces_all_matching_admissions_without_old_completion_evicting_new_work() {
    let mut deep = key();
    deep.lines = 4000;
    for key in [key(), deep] {
        let registry = Captures::default();
        let receipt = receipt();
        let old_cells = frame("before mutation");
        let (entry, release_old, work) = held(move || old_cells);
        let mut old = Box::pin(registry.run(None, Some(key.clone()), work));
        assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
        bounded(entry).await.unwrap();
        let mut other_server = receipt.server.as_ref().clone();
        other_server.birth.start_id.push('x');
        registry.invalidate("another-session", &receipt.server);
        registry.invalidate(&key.name, &other_server);
        let mut old_waiter =
            Box::pin(registry.run(None, Some(key.clone()), || panic!("unrelated invalidation")));
        assert!(matches!(
            futures_util::poll!(&mut old_waiter),
            Poll::Pending
        ));
        registry.invalidate(&key.name, &receipt.server);
        let new_cells = frame("after mutation");
        let (entry, release_new, work) = held(move || new_cells);
        let mut new = Box::pin(registry.run(None, Some(key.clone()), work));
        assert!(matches!(futures_util::poll!(&mut new), Poll::Pending));
        bounded(entry).await.unwrap();
        release_old.send(()).unwrap();
        assert_eq!(
            bounded(old).await.unwrap().result.unwrap().content,
            "before mutation"
        );
        assert_eq!(
            bounded(old_waiter).await.unwrap().result.unwrap().content,
            "before mutation"
        );
        let mut new_waiter =
            Box::pin(registry.run(None, Some(key), || panic!("old flight evicted replacement")));
        assert!(matches!(
            futures_util::poll!(&mut new_waiter),
            Poll::Pending
        ));
        release_new.send(()).unwrap();
        let new = bounded(new).await.unwrap().result.unwrap();
        assert_eq!(new.content, "after mutation");
        assert!(Arc::ptr_eq(
            &new,
            &bounded(new_waiter).await.unwrap().result.unwrap()
        ));
        assert!(registry.state.lock().unwrap().flights.is_empty());
    }
}

#[tokio::test]
async fn captures_spanning_a_write_never_admit_pollers_before_during_or_after_it() {
    for outcome in 0..3 {
        let registry = Captures::default();
        let target = receipt();
        let (entry, release_old, work) = held(|| frame("before write"));
        let mut old = Box::pin(registry.run(None, Some(key()), work));
        assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
        bounded(entry).await.unwrap();
        let writing = registry.writing(&target);
        let (entry, release_during, work) = held(|| frame("during write"));
        let mut during = Box::pin(registry.run(None, Some(key()), work));
        assert!(matches!(futures_util::poll!(&mut during), Poll::Pending));
        bounded(entry).await.unwrap();
        for _ in 0..2 {
            let poller = bounded(registry.run(None, Some(key()), || frame("independent")))
                .await
                .unwrap();
            assert_eq!(poller.result.unwrap().content, "independent");
        }
        let finished = std::panic::catch_unwind(|| -> anyhow::Result<()> {
            let _writing = writing;
            match outcome {
                1 => anyhow::bail!("write refused"),
                2 => panic!("write panicked"),
                _ => Ok(()),
            }
        });
        match outcome {
            0 => assert!(finished.unwrap().is_ok()),
            1 => assert!(finished.unwrap().is_err()),
            _ => assert!(finished.is_err()),
        }
        let (entry, release_after, work) = held(|| frame("after write"));
        let mut after = Box::pin(registry.run(None, Some(key()), work));
        assert!(matches!(futures_util::poll!(&mut after), Poll::Pending));
        bounded(entry).await.unwrap();
        release_old.send(()).unwrap();
        release_during.send(()).unwrap();
        assert_eq!(
            bounded(old).await.unwrap().result.unwrap().content,
            "before write"
        );
        assert_eq!(
            bounded(during).await.unwrap().result.unwrap().content,
            "during write"
        );
        let mut waiter =
            Box::pin(registry.run(None, Some(key()), || panic!("post-write duplicate")));
        assert!(matches!(futures_util::poll!(&mut waiter), Poll::Pending));
        release_after.send(()).unwrap();
        let after = bounded(after).await.unwrap().result.unwrap();
        assert_eq!(after.content, "after write");
        assert!(Arc::ptr_eq(
            &after,
            &bounded(waiter).await.unwrap().result.unwrap()
        ));
        let state = registry.state.lock().unwrap();
        assert!(state.flights.is_empty());
        assert!(state.writers.is_empty());
    }
}

#[test]
fn overlapping_writers_fence_all_panes_aliases_and_depths_only_on_their_server() {
    let registry = Captures::default();
    let target = receipt();
    let mut alias = key();
    alias.name = "another-name".into();
    let mut deep = key();
    deep.lines = 4000;
    let mut other_pane = key();
    observation(&mut other_pane).identity.pane_id.push('2');
    let sibling = other_pane.target.clone();
    let matching = [key(), alias, deep, other_pane];
    let old: Vec<_> = matching
        .iter()
        .map(|key| registry.admit(key.clone(), None))
        .collect();
    let mut other_server = key();
    Arc::make_mut(&mut observation(&mut other_server).server)
        .birth
        .start_id
        .push('2');
    let untouched = registry.admit(other_server.clone(), None);
    let first = registry.writing(&target);
    let second = registry.writing(&sibling);
    assert!(Arc::ptr_eq(
        &untouched.cell,
        &registry.admit(other_server, None).cell
    ));
    for (key, original) in matching.iter().zip(&old) {
        let during = registry.admit(key.clone(), None);
        assert!(!Arc::ptr_eq(&original.cell, &during.cell));
        assert!(!Arc::ptr_eq(
            &during.cell,
            &registry.admit(key.clone(), None).cell
        ));
    }
    drop(first);
    let during: Vec<_> = matching
        .iter()
        .map(|key| registry.admit(key.clone(), None))
        .collect();
    for (key, active) in matching.iter().zip(&during) {
        assert!(!Arc::ptr_eq(
            &active.cell,
            &registry.admit(key.clone(), None).cell
        ));
    }
    drop(second);
    for ((key, original), active) in matching.iter().zip(&old).zip(&during) {
        let after = registry.admit(key.clone(), None);
        assert!(!Arc::ptr_eq(&original.cell, &after.cell));
        assert!(!Arc::ptr_eq(&active.cell, &after.cell));
        assert!(Arc::ptr_eq(
            &after.cell,
            &registry.admit(key.clone(), None).cell
        ));
    }
}

#[tokio::test]
async fn different_targets_depths_and_server_incarnations_never_join() {
    let changes: &[fn(&mut Key)] = &[
        |key| key.name = format!("{}x", key.name).into(),
        |key| key.lines += 1,
        |key| observation(key).identity.session_id.push('2'),
        |key| observation(key).identity.pane_id.push('2'),
        |key| observation(key).identity.pane_pid = None,
        |key| Arc::make_mut(&mut observation(key).server).socket.push('x'),
        |key| Arc::make_mut(&mut observation(key).server).pid += 1,
        |key| {
            Arc::make_mut(&mut observation(key).server)
                .birth
                .boot_id
                .push('x')
        },
        |key| {
            Arc::make_mut(&mut observation(key).server)
                .birth
                .start_id
                .push('x')
        },
    ];
    let registry = Captures::default();
    let (entry, release, work) = held(|| frame("original"));
    let mut original = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut original), Poll::Pending));
    bounded(entry).await.unwrap();
    for change in changes {
        let mut variant = key();
        change(&mut variant);
        let result = bounded(registry.run(None, Some(variant), || frame("independent")))
            .await
            .unwrap();
        assert_eq!(result.result.unwrap().content, "independent");
    }
    release.send(()).unwrap();
    bounded(original).await.unwrap();
    assert!(registry.state.lock().unwrap().flights.is_empty());
}

#[tokio::test]
async fn unbound_capture_bypasses_sharing() {
    let registry = Captures::default();
    let key = Key::new(&"live-session".into(), 50, None, true);
    assert!(key.is_none());
    let (entry, release, work) = held(|| frame("first"));
    let mut first = Box::pin(registry.run(None, key.clone(), work));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let second = bounded(registry.run(None, key, || frame("second")))
        .await
        .unwrap();
    assert_eq!(second.result.unwrap().content, "second");
    release.send(()).unwrap();
    bounded(first).await.unwrap();
}

#[tokio::test]
async fn errors_are_shared_without_losing_type_or_pane_reset_and_never_reused() {
    let registry = Captures::default();
    let (entry, release, work) = held(|| (Err(crate::tmux::InputTargetChanged.into()), None));
    let mut first = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let mut second = Box::pin(registry.run(None, Some(key()), || panic!("duplicate error")));
    assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
    release.send(()).unwrap();
    let first = bounded(first).await.unwrap();
    let second = bounded(second).await.unwrap();
    let error = first.result.unwrap_err();
    assert!(error.is::<crate::tmux::InputTargetChanged>());
    assert!(Arc::ptr_eq(&error, &second.result.unwrap_err()));
    assert!(first.pane0.is_none() && second.pane0.is_none());
    let empty = registry
        .run(None, Some(key()), || (Ok(WindowCapture::default()), None))
        .await
        .unwrap();
    assert!(empty.result.unwrap().content.is_empty());
    assert!(empty.pane0.is_none());
    let fresh = registry
        .run(None, Some(key()), || frame("recovered"))
        .await
        .unwrap();
    assert_eq!(fresh.result.unwrap().content, "recovered");
}

#[tokio::test]
async fn canceled_initializer_releases_waiter_and_canceled_last_caller_leaves_no_entry() {
    let registry = Captures::default();
    let (done, finished) = tokio::sync::oneshot::channel();
    let (entry, release, work) = held(|| frame("detached"));
    let mut first = Box::pin(registry.run(None, Some(key()), move || {
        let result = work();
        let _ = done.send(());
        result
    }));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let mut waiter = Box::pin(registry.run(None, Some(key()), || frame("retried")));
    assert!(matches!(futures_util::poll!(&mut waiter), Poll::Pending));
    drop(first);
    assert_eq!(
        bounded(waiter).await.unwrap().result.unwrap().content,
        "retried"
    );
    release.send(()).unwrap();
    bounded(finished).await.unwrap();
    let (entry, release, work) = held(|| frame("abandoned"));
    let mut last = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut last), Poll::Pending));
    bounded(entry).await.unwrap();
    drop(last);
    assert!(registry.state.lock().unwrap().flights.is_empty());
    release.send(()).unwrap();
}

#[cfg(unix)]
async fn shared_tmux_sample(
    registry: &Captures,
    name: &str,
    receipt: &Arc<LegacyToolObservation>,
    lines: usize,
) -> Snapshot {
    let name: Arc<str> = name.into();
    let key = Key::new(&name, lines, Some(receipt), true);
    let bound = receipt.clone();
    let (entry, release, work) = held(move || sample(&name, lines, Some(&bound), None));
    let mut first = Box::pin(registry.run(None, key.clone(), work));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let mut second = Box::pin(registry.run(None, key, || panic!("duplicate tmux snapshot")));
    assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
    release.send(()).unwrap();
    let first = bounded(first).await.unwrap();
    let second = bounded(second).await.unwrap();
    assert!(Arc::ptr_eq(
        first.result.as_ref().unwrap(),
        second.result.as_ref().unwrap()
    ));
    assert_eq!(first.pane0, second.pane0);
    first
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn shared_tmux_snapshots_keep_foreign_pipe_split_redraw_and_authoritative_history(
) -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let dir = tempfile::tempdir()?;
    let pane = crate::tmux::test_helpers::TmuxTestSession::new("aoe_test_shared_snapshot");
    let session = crate::tmux::Session::from_name(pane.name());
    session.create("/tmp", Some("i=0; while [ \"$i\" -lt 80 ]; do printf 'HISTORY-%03d\\n' \"$i\"; i=$((i+1)); done; printf 'READY\\n'; exec cat"), "default")?;
    let original = crate::tmux::test_helpers::only_pane_id(pane.name());
    crate::tmux::test_helpers::wait_for_pane_text(&original, "READY");
    let (receipt, _, _) =
        crate::tmux::utils::observe_pane(pane.name(), &crate::tmux::TmuxCommandDeadline::new())?
            .unwrap();
    let receipt = Arc::new(receipt);
    let run = |args: &[&str]| -> anyhow::Result<String> {
        let output =
            crate::tmux::TmuxCommandDeadline::new().run(crate::tmux::tmux_command().args(args))?;
        anyhow::ensure!(output.status.success(), "{args:?}: {:?}", output.stderr);
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let sink = dir.path().join("foreign-pipe");
    let pipe = format!(
        "cat > {}",
        crate::session::environment::shell_escape(&sink.to_string_lossy())
    );
    run(&["pipe-pane", "-t", &original, &pipe])?;
    let registry = Captures::default();
    let deep = shared_tmux_sample(&registry, pane.name(), &receipt, 200)
        .await
        .result
        .unwrap();
    assert!(deep.content.contains("HISTORY-000"));
    assert!(deep.cursor.is_some_and(|cursor| cursor.history_size > 0));
    run(&["clear-history", "-t", &original])?;
    let cleared = shared_tmux_sample(&registry, pane.name(), &receipt, 200)
        .await
        .result
        .unwrap();
    assert!(!cleared.content.contains("HISTORY-000"));
    let sibling = run(&[
        "split-window",
        "-d",
        "-h",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        &original,
        "printf 'SIBLING_READY\\n'; exec cat",
    ])?;
    crate::tmux::test_helpers::wait_for_pane_text(&sibling, "SIBLING_READY");
    let split = shared_tmux_sample(&registry, pane.name(), &receipt, 50)
        .await
        .result
        .unwrap();
    assert!(split.content.contains("SIBLING_READY"));
    assert!(split
        .cursor
        .is_some_and(|cursor| cursor.composite_pane0.is_some()));
    run(&["send-keys", "-t", &sibling, "-l", "SIBLING_REDRAW"])?;
    run(&["send-keys", "-t", &sibling, "Enter"])?;
    crate::tmux::test_helpers::wait_for_pane_text(&sibling, "SIBLING_REDRAW");
    let redraw = shared_tmux_sample(&registry, pane.name(), &receipt, 50)
        .await
        .result
        .unwrap();
    assert!(redraw.content.contains("SIBLING_REDRAW"));
    assert_eq!(
        run(&["display-message", "-p", "-t", &original, "#{pane_pipe}"])?,
        "1"
    );
    run(&["send-keys", "-t", &original, "-l", "PIPE_AFTER_SHARED"])?;
    run(&["send-keys", "-t", &original, "Enter"])?;
    bounded(async {
        while !std::fs::read_to_string(&sink)
            .unwrap_or_default()
            .contains("PIPE_AFTER_SHARED")
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_sibling_viewer_polling_across_enter_does_not_reuse_the_old_split() -> anyhow::Result<()>
{
    use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_text, TmuxTestSession};
    use crate::tmux::{Session, TmuxCommandDeadline};

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let pane = TmuxTestSession::new("aoe_test_split_enter");
    let session = Session::from_name(pane.name());
    session.create(
        "/tmp",
        Some(
            r#"stty -echo; printf 'READY\n'; read -r line; printf 'ENTER:%s\n' "$line"; sleep 60"#,
        ),
        "default",
    )?;
    let original = only_pane_id(pane.name());
    wait_for_pane_text(&original, "READY");
    let target = session.observe_input_pane(&original)?;
    let split = TmuxCommandDeadline::new().run(crate::tmux::tmux_command().args([
        "split-window",
        "-bdhP",
        "-F",
        "#{pane_id}",
        "-t",
        &original,
        "sleep 60",
    ]))?;
    assert!(split.status.success(), "{:?}", split.stderr);
    let (sibling, _, _) =
        crate::tmux::utils::observe_pane(pane.name(), &TmuxCommandDeadline::new())?.unwrap();
    assert_eq!(
        sibling.identity.pane_id,
        String::from_utf8_lossy(&split.stdout).trim()
    );
    let sibling = Arc::new(sibling);
    Session::send_observed_input_body(&target, "SET", true)?;

    let registry = Captures::default();
    let key = Key::new(&pane.name().into(), 50, Some(&sibling), true);
    let before = session.capture_bound_window_with_wraps(50, &sibling)?;
    assert!(before.content.contains("READY") && !before.content.contains("ENTER:SET"));
    let (entry, release, work) = held(move || (Ok(before), None));
    let mut old = Box::pin(registry.run(None, key.clone(), work));
    assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
    bounded(entry).await.unwrap();

    let _writing = registry.writing(&target);
    Session::submit_observed_input(&target)?;
    wait_for_pane_text(&original, "ENTER:SET");
    let name = pane.name().to_owned();
    let mut poller =
        Box::pin(registry.run(None, key, move || sample(&name, 50, Some(&sibling), None)));
    let first_poll = futures_util::poll!(&mut poller);
    release.send(()).unwrap();
    bounded(old).await.unwrap().result.unwrap();
    let after = match first_poll {
        Poll::Ready(result) => result,
        Poll::Pending => bounded(poller).await,
    }
    .unwrap()
    .result
    .unwrap();
    assert!(
        after.content.contains("ENTER:SET"),
        "sibling reused the pre-Enter frame: {:?}",
        after.content
    );
    Ok(())
}

#[tokio::test]
async fn blocking_panic_reaches_all_waiters_as_join_failure_and_next_capture_recovers() {
    let registry = Captures::default();
    let (entry, release, work) = held(|| panic!("capture panic"));
    let mut first = Box::pin(registry.run(None, Some(key()), work));
    assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
    bounded(entry).await.unwrap();
    let mut second = Box::pin(registry.run(None, Some(key()), || panic!("duplicate panic")));
    assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
    release.send(()).unwrap();
    let first = bounded(first).await.err().unwrap();
    let second = bounded(second).await.err().unwrap();
    assert!(first.is_panic());
    assert!(Arc::ptr_eq(&first, &second));
    let next = registry
        .run(None, Some(key()), || frame("recovered"))
        .await
        .unwrap();
    assert_eq!(next.result.unwrap().content, "recovered");
    assert!(registry.state.lock().unwrap().flights.is_empty());
}
