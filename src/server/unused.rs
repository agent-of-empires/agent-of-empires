//! Finds the unused Sessions, which the dashboard and the TUI mark, and archives them when the
//! setting says so. `session::unused` has what a row alone can tell.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::state::AppState;
use crate::session::config::UnusedSessions;
use crate::session::unused::{ARCHIVE_AFTER, MARK_AFTER};
use crate::session::{hiding_group, pinned_workspaces, Group, Instance, SessionBucket, Status};
use crate::time::{Duration, Timestamp};

const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The count of a Session in use restarts once it is this old: exact to an hour without a write
/// on every look.
const RESTART_AFTER: Duration = Duration::hours(1);

/// Who archives unused Sessions: the user, or the setting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchivedBy {
    User,
    Setting,
}

#[derive(Default)]
pub struct Unused {
    /// The unused Sessions of the last look, with the start of their count.
    found: Mutex<HashMap<String, Timestamp>>,
    /// Sessions open in a browser or the TUI, and closed ones whose count has yet to restart.
    views: Mutex<HashMap<String, Weak<()>>>,
    /// One look at a time, so an older one can't bring marks back.
    looking: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Unused {
    /// When an unused Session's count started. Any use since the last look clears it.
    pub(crate) fn since(&self, row: &Instance, pinned: &HashSet<String>) -> Option<Timestamp> {
        let start = *lock(&self.found).get(&row.id)?;
        (!self.was_opened(&row.id) && row.unused_since(pinned) == Some(start)).then_some(start)
    }

    fn was_opened(&self, id: &str) -> bool {
        lock(&self.views).contains_key(id)
    }

    /// The Sessions the setting archives now.
    fn due(&self) -> Vec<String> {
        let now = Timestamp::now();
        lock(&self.found)
            .iter()
            .filter(|(_, start)| now - **start >= ARCHIVE_AFTER)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// A Session is in use while the returned guard lives, and its count restarts: reading does not
/// move `last_accessed_at`.
pub(crate) fn open_view(state: &Arc<AppState>, id: &str) -> Arc<()> {
    let view = {
        let mut views = lock(&state.unused.views);
        let view = views.get(id).and_then(Weak::upgrade).unwrap_or_default();
        views.insert(id.to_owned(), Arc::downgrade(&view));
        view
    };
    // Not left to the next look: the computer may be shut down before.
    if !state.read_only {
        let (writer, opened) = (state.clone(), HashSet::from([id.to_owned()]));
        state.runtime.work.spawn("server.unused_open", async move {
            restart_counts(&writer, &opened).await;
        });
    }
    view
}

pub(crate) async fn watch(state: Arc<AppState>) {
    let mut every = tokio::time::interval(LOOK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Not at the start: the Daemon has to see what runs first, and browsers to come back.
    let mut archives = false;
    loop {
        tokio::select! {
            _ = every.tick() => {}
            _ = state.shutdown.cancelled() => return,
        }
        if look(&state).await == Some(UnusedSessions::MarkAndArchive) && archives {
            let due = state.unused.due();
            if !due.is_empty() {
                let outcome =
                    super::api::sessions::archive_unused(&state, due, ArchivedBy::Setting).await;
                tracing::info!(target: "session.unused", ?outcome, "archived unused sessions");
            }
        }
        archives = true;
    }
}

/// Also refreshes whether unread Sessions count: every Client can change that in the file.
fn setting() -> anyhow::Result<UnusedSessions> {
    let session = crate::session::Config::load()?.session;
    crate::session::set_unread_enabled(session.unread_indicator);
    Ok(session.unused_sessions)
}

/// Brings the marks in the Session list up to date and returns the setting, or `None` when what
/// is in use can't be told. Off marks nothing, but uses count for when it is changed again.
pub(crate) async fn look(state: &Arc<AppState>) -> Option<UnusedSessions> {
    let _one = state.unused.looking.lock().await;
    let looked = async {
        let setting = tokio::task::spawn_blocking(setting).await??;
        if setting == UnusedSessions::Off {
            // First, because tmux may not answer.
            mark(state, HashMap::new()).await?;
        }
        let (found, in_use) = find(state).await?;
        restart_counts(state, &in_use).await;
        if setting != UnusedSessions::Off {
            mark(state, found).await?;
        }
        anyhow::Ok(setting)
    };
    let looked = looked.await.inspect_err(|error| {
        tracing::warn!(target: "session.unused", "looking for unused sessions failed: {error:#}");
    });
    looked.ok()
}

async fn mark(state: &Arc<AppState>, found: HashMap<String, Timestamp>) -> anyhow::Result<()> {
    let before = std::mem::replace(&mut *lock(&state.unused.found), found.clone());
    if before != found {
        state.runtime.bump_projection();
        state.runtime.publish(state).await?;
    }
    Ok(())
}

/// The unused Sessions with the start of their count, and those in use whose count has to restart.
async fn find(state: &AppState) -> anyhow::Result<(HashMap<String, Timestamp>, HashSet<String>)> {
    let now = Timestamp::now();
    let rows: Vec<Instance> = {
        let rows = state.instances.read().await;
        let listed = |row: &&Instance| row.effective_bucket() == SessionBucket::Active;
        rows.iter().filter(listed).cloned().collect()
    };
    let hidden: HashSet<&str> = {
        let metadata = state.canonical_metadata.read().await;
        let hidden = |row: &&Instance| super::state::hidden_in(row, &metadata.profiles);
        rows.iter()
            .filter(hidden)
            .map(|row| row.id.as_str())
            .collect()
    };
    let pinned = pinned_workspaces(&rows);
    let busy = tokio::task::spawn_blocking(crate::tmux::busy_session_names).await??;

    let counted: Vec<&Instance> = rows.iter().filter(|row| old_count(row)).collect();
    lock(&state.unused.views)
        .retain(|id, view| view.strong_count() > 0 || counted.iter().any(|row| row.id == *id));
    let building = crate::session::sessions_building_sandbox_image();
    let (mut found, mut in_use) = (HashMap::new(), HashSet::new());
    for row in counted {
        let start = row.unused_count_start();
        if row.unused_since(&pinned).is_none()
            || hidden.contains(row.id.as_str())
            || manages(&rows, &row.id)
            || state.unused.was_opened(&row.id)
            || has_terminal(&busy, &row.id)
            || building.contains(&row.id)
            || has_work(state, &row.id).await
        {
            in_use.insert(row.id.clone());
        } else if now - start >= MARK_AFTER {
            found.insert(row.id.clone(), start);
        }
    }
    Ok((found, in_use))
}

/// Whether it manages one that is still in the list. That one could no longer write to it.
fn manages(rows: &[Instance], id: &str) -> bool {
    rows.iter().any(|row| {
        row.parent_session_id.as_deref() == Some(id)
            && row.effective_bucket() == SessionBucket::Active
    })
}

/// Whether one of the busy tmux sessions belongs to this Session.
fn has_terminal(busy: &HashSet<String>, id: &str) -> bool {
    crate::tmux::any_owned_live_pane(busy.iter().map(String::as_str), id, |_| false)
}

/// A younger count has just restarted, or needs no restart.
fn old_count(row: &Instance) -> bool {
    Timestamp::now() - row.unused_count_start() >= RESTART_AFTER
}

/// Without this, a Session kept for a week would be archived the minute it is no longer kept.
async fn restart_counts(state: &Arc<AppState>, in_use: &HashSet<String>) {
    let _namespace = state.profile_namespace.read().await;
    let mut by_profile: HashMap<String, HashSet<String>> = HashMap::new();
    for row in state.instances.read().await.iter() {
        if in_use.contains(&row.id) && old_count(row) {
            let ids = by_profile.entry(row.source_profile.clone()).or_default();
            ids.insert(row.id.clone());
        }
    }
    for (profile, ids) in by_profile {
        let restart = move |rows: &mut Vec<Instance>| {
            for row in rows.iter_mut().filter(|row| ids.contains(&row.id)) {
                row.restart_unused_count();
            }
        };
        // A failed write is logged there, and the next look tries again.
        _ = super::api::sessions::commit_profile_update(
            state,
            profile,
            "restart unused count",
            restart,
            None,
        )
        .await;
    }
}

/// Whether a structured Agent still works in the background, or stopped at a usage limit. What
/// can't be read counts as work.
pub(crate) async fn has_work(state: &AppState, id: &str) -> bool {
    use super::acp_reconciler::{holds_worker, query_store};
    let structured = |row: &Instance| row.id == id && row.is_structured();
    if !state.instances.read().await.iter().any(structured) {
        return false;
    }
    if state.acp_supervisor.running_lease(id).is_some() && holds_worker(state, id).await {
        return true;
    }
    let park = query_store(&state.acp_event_store, id, "usage limit", |store, id| {
        store.rate_limit_park(id)
    });
    !matches!(
        park.await,
        Some(Ok(crate::acp::event_store::ControlKnowledge::Known(None)))
    )
}

/// Decides in the save that archives a Session, on the rows and Groups that save has read. The
/// rest is as the last look saw it, and every archive starts with one. Only `has_work`, which
/// waits for the Agent, is asked again before the save.
pub(crate) fn still_unused(
    state: &Arc<AppState>,
    id: &str,
    by: ArchivedBy,
    rows: &[Instance],
    groups: &[Group],
) -> anyhow::Result<bool> {
    // Not left to that look: a terminal attaches without telling the Daemon, and this save may
    // have waited for its locks. First, because the rest takes no time.
    if has_terminal(&crate::tmux::busy_session_names()?, id) {
        drop(open_view(state, id));
        return Ok(false);
    }
    if crate::session::sessions_building_sandbox_image().contains(id) {
        return Ok(false);
    }
    if by == ArchivedBy::Setting && setting()? != UnusedSessions::MarkAndArchive {
        return Ok(false);
    }
    let known = {
        let rows = state.instances.blocking_read();
        let row = rows.iter().find(|row| row.id == id && !manages(&rows, id));
        // With the pins of other profiles, which this save has not read.
        row.and_then(|row| state.unused.since(row, &pinned_workspaces(rows.iter())))
    };
    let stored = rows.iter().find(|row| row.id == id);
    let Some((known, stored)) = known.zip(stored) else {
        return Ok(false);
    };
    // Another process may have changed the file. What runs isn't in it.
    let mut stored = stored.clone();
    stored.status = Status::Stopped;
    let start = stored.unused_since(&pinned_workspaces(rows));
    let unused = start.is_some_and(|start| start <= known) && !manages(rows, id);
    Ok(unused && hiding_group(&stored.group_path, groups).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::{
        build_native_test_app_state, load_instances_from_disk_for_test,
    };

    fn row(title: &str, days: i64) -> Instance {
        let mut row = Instance::new(title, "/tmp");
        row.source_profile = "test".into();
        row.created_at = Timestamp::now() - Duration::days(days);
        row
    }

    async fn until(reached: impl Fn() -> bool) -> anyhow::Result<()> {
        let wait = async {
            while !reached() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        Ok(tokio::time::timeout(std::time::Duration::from_secs(10), wait).await?)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn finds_only_what_nobody_uses_or_keeps() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let (due, marked, opened) = (row("due", 10), row("marked", 4), row("opened", 10));
        let (mut pinned, manager, mut managed) =
            (row("pinned", 10), row("manager", 10), row("managed", 10));
        pinned.pinned_at = Some(pinned.created_at);
        managed.status = Status::Running;
        managed.parent_session_id = Some(manager.id.clone());
        let opened_id = opened.id.clone();
        let rows = vec![due, marked, opened, pinned, manager, managed];
        let state = build_native_test_app_state(rows).await;

        drop(open_view(&state, &opened_id));
        assert_eq!(look(&state).await, Some(UnusedSessions::Mark));
        let due = state.unused.due();
        for row in load_instances_from_disk_for_test("test") {
            let title = row.title.as_str();
            let unused = ["due", "marked"].contains(&title);
            let found = lock(&state.unused.found).contains_key(&row.id);
            assert_eq!(found, unused, "{title}");
            assert_eq!(due.contains(&row.id), title == "due", "{title}");
            assert_eq!(row.unused_reset_at.is_some(), !unused, "{title}");
        }

        crate::session::config::update_config(|config| {
            config.session.unused_sessions = UnusedSessions::Off;
        })?;
        look(&state).await;
        assert!(lock(&state.unused.found).is_empty(), "Off");
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn decides_in_the_save_that_archives() -> anyhow::Result<()> {
        use super::super::api::sessions::archive_unused;
        use crate::session::{acquire_storage_flock, get_profile_dir, STORAGE_LOCK_FILENAME};
        use crate::tmux::test_helpers::{tmux_available, TmuxTestSession};
        let _home = crate::session::test_support::isolate_app_dir();
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let rows = ["terminal", "opened", "pinned", "unused"].map(|title| row(title, 10));
        let ids = rows.each_ref().map(|row| row.id.clone());
        let state = build_native_test_app_state(rows.to_vec()).await;
        look(&state).await;
        let archive = |ids: &[String], by| {
            let (state, ids) = (state.clone(), ids.to_vec());
            async move {
                let outcome = archive_unused(&state, ids, by).await;
                assert!(outcome.failed.is_empty());
                outcome.archived
            }
        };
        let by_setting = archive(&ids, ArchivedBy::Setting).await;
        assert!(by_setting.is_empty(), "the default only marks");

        // Another process pins one in the file, which the Daemon hasn't read yet.
        crate::session::Storage::open_unwatched("test")?.update(|rows, _| {
            rows[2].pinned_at = Some(Timestamp::now());
            Ok(())
        })?;
        assert!(archive(&ids[2..3], ArchivedBy::User).await.is_empty());

        let held = acquire_storage_flock(&get_profile_dir("test")?, STORAGE_LOCK_FILENAME)?;
        let waiting = tokio::spawn(archive(&ids, ArchivedBy::User));
        // Its first save holds this lock by now and waits for the one held here.
        until(|| state.publication.try_read().is_err()).await?;
        let name = format!("{}side_{}", crate::tmux::TERMINAL_PREFIX, &ids[0][..8]);
        let shell = TmuxTestSession::from_name(name);
        let open = ["new-session", "-d", "-s", shell.name()];
        assert!(crate::tmux::tmux_command().args(open).status()?.success());
        drop(open_view(&state, &ids[1]));
        drop(held);
        assert_eq!(waiting.await?, ids[3..]);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_sandbox_image_build_is_use() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let row = row("building", 10);
        let id = row.id.clone();
        let state = build_native_test_app_state(vec![row.clone()]).await;
        look(&state).await;
        let unused = || {
            let (state, id, rows) = (state.clone(), id.clone(), [row.clone()]);
            let decide = move || still_unused(&state, &id, ArchivedBy::User, &rows, &[]);
            tokio::task::spawn_blocking(decide)
        };
        let listed = || async {
            let building = crate::session::sessions_building_sandbox_image();
            let workers = HashMap::new();
            crate::server::api::sessions::project_sessions(
                &state,
                &workers,
                &HashMap::new(),
                &building,
            )
            .await
            .unwrap()
            .remove(0)
        };
        assert!(unused().await??);
        assert!(listed().await.unused_since.is_some());

        let _build = crate::session::begin_sandbox_image_build(&id);
        assert!(!unused().await??, "started after the last look");
        assert_eq!(listed().await.unused_since, None);
        look(&state).await;
        assert!(lock(&state.unused.found).is_empty());
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_preview_is_use_only_while_its_client_says_it_is_open() -> anyhow::Result<()> {
        use crate::acp::client::{ws_connect, ws_connect_with};
        use crate::daemon::{DaemonEndpoint, Source};
        let _home = crate::session::test_support::isolate_app_dir();
        let row = row("session", 10);
        let id = row.id.clone();
        let state = build_native_test_app_state(vec![row]).await;
        let stream = axum::routing::get(crate::server::acp_ws::acp_ws);
        let app = axum::Router::new()
            .route("/sessions/{id}/acp/ws", stream)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let open = || lock(&state.unused.views).get(&id).map(Weak::strong_count);
        let restarted = || {
            let rows = state.instances.try_read();
            rows.is_ok_and(|rows| rows[0].unused_reset_at.is_some())
        };

        // Block replay before connecting, but leave the hello and view messages free.
        let endpoint = DaemonEndpoint::new(url, None, Source::Env);
        let held = state.instances.write().await;
        let preview = ws_connect_with(&endpoint, &id, 0, false).await?;
        assert_eq!(open(), None);
        assert!(held[0].unused_reset_at.is_none());
        // Opened and left at once is still a use, also when the preview goes with it.
        preview.set_opened(true);
        preview.set_opened(false);
        drop(preview);
        until(|| open() == Some(0)).await?;
        drop(held);
        until(restarted).await?;
        let preview = ws_connect_with(&endpoint, &id, 0, false).await?;
        preview.set_opened(true);
        until(|| open() == Some(1)).await?;
        preview.set_opened(false);
        until(|| open() == Some(0)).await?;
        let _dashboard = ws_connect(&endpoint, &id, 0).await?;
        assert_eq!(open(), Some(1));
        Ok(())
    }
}
