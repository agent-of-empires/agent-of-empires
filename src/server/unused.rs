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

/// A Session is in use while the returned guard lives, and the next look restarts its count:
/// reading does not move `last_accessed_at`.
pub(crate) fn open_view(state: &Arc<AppState>, id: &str) -> Arc<()> {
    let view = {
        let mut views = lock(&state.unused.views);
        let view = views.get(id).and_then(Weak::upgrade).unwrap_or_default();
        views.insert(id.to_owned(), Arc::downgrade(&view));
        view
    };
    // A marked one could be archived next, so its restart doesn't wait for the minute.
    if lock(&state.unused.found).contains_key(id) {
        let looker = state.clone();
        state.runtime.work.spawn("server.unused_open", async move {
            look(&looker).await;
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
        let (mut found, in_use) = find(state).await?;
        restart_counts(state, &in_use).await;
        if setting == UnusedSessions::Off {
            found.clear();
        }
        let before = std::mem::replace(&mut *lock(&state.unused.found), found.clone());
        if before != found {
            state.runtime.bump_projection();
            state.runtime.publish(state).await?;
        }
        anyhow::Ok(setting)
    };
    let looked = looked.await.inspect_err(|error| {
        tracing::warn!(target: "session.unused", "looking for unused sessions failed: {error:#}");
    });
    looked.ok()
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
    // One that manages others stays as long as they do: archived, it takes no messages.
    let managers: HashSet<&str> = rows
        .iter()
        .filter_map(|row| row.parent_session_id.as_deref())
        .collect();
    let pinned = pinned_workspaces(&rows);
    let busy = tokio::task::spawn_blocking(crate::tmux::busy_session_names).await??;

    // A count this young has just restarted, or needs no restart.
    let counted = |row: &&Instance| now - row.unused_count_start() >= RESTART_AFTER;
    let counted: Vec<&Instance> = rows.iter().filter(counted).collect();
    lock(&state.unused.views).retain(|id, view| {
        view.strong_count() > 0 || counted.iter().any(|row| row.id == *id)
    });
    let (mut found, mut in_use) = (HashMap::new(), HashSet::new());
    for row in counted {
        let start = row.unused_count_start();
        if row.unused_since(&pinned).is_none()
            || hidden.contains(row.id.as_str())
            || managers.contains(row.id.as_str())
            || state.unused.was_opened(&row.id)
            || crate::tmux::any_owned_live_pane(busy.iter().map(String::as_str), &row.id, |_| false)
            || row.is_structured() && has_work(state, &row.id).await
        {
            in_use.insert(row.id.clone());
        } else if now - start >= MARK_AFTER {
            found.insert(row.id.clone(), start);
        }
    }
    Ok((found, in_use))
}

/// Without this, a Session kept for a week would be archived the minute it is no longer kept.
async fn restart_counts(state: &Arc<AppState>, in_use: &HashSet<String>) {
    let _namespace = state.profile_namespace.read().await;
    let mut by_profile: HashMap<String, HashSet<String>> = HashMap::new();
    for row in state.instances.read().await.iter() {
        if in_use.contains(&row.id) {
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
        let _ = super::api::sessions::commit_profile_update(
            state,
            profile,
            "restart unused count",
            restart,
            None,
        )
        .await;
    }
}

/// Whether the Agent still works in the background, or stopped at a usage limit. What can't be
/// read counts as work.
async fn has_work(state: &AppState, id: &str) -> bool {
    use super::acp_reconciler::{holds_worker, query_store};
    if state.acp_supervisor.running_lease(id).is_some() && holds_worker(state, id).await {
        return true;
    }
    let park = query_store(&state.acp_event_store, id, "usage limit", |store, id| {
        store.rate_limit_park_checked(id)
    });
    !matches!(park.await, Some(Ok(None)))
}

/// Decides in the save that archives a Session, on the rows and Groups that save has read. The
/// rest is as the last look saw it, and every archive starts with one.
pub(crate) fn still_unused(
    state: &AppState,
    id: &str,
    by: ArchivedBy,
    rows: &[Instance],
    groups: &[Group],
) -> anyhow::Result<bool> {
    if by == ArchivedBy::Setting && setting()? != UnusedSessions::MarkAndArchive {
        return Ok(false);
    }
    let pinned = pinned_workspaces(rows);
    let known = {
        let rows = state.instances.blocking_read();
        let row = rows.iter().find(|row| row.id == id);
        row.and_then(|row| state.unused.since(row, &pinned))
    };
    let stored = rows.iter().find(|row| row.id == id);
    let Some((known, stored)) = known.zip(stored) else {
        return Ok(false);
    };
    // Another process may have changed the file. What runs isn't in it.
    let mut stored = stored.clone();
    stored.status = Status::Stopped;
    let unused = stored.unused_since(&pinned).is_some_and(|s| s <= known);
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
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let rows = ["unused", "pinned", "opened"].map(|title| row(title, 10));
        let [unused, pinned, opened] = rows.each_ref().map(|row| row.id.clone());
        let state = build_native_test_app_state(rows.to_vec()).await;
        look(&state).await;
        let archive = |id: &str, by| {
            let (state, ids) = (state.clone(), vec![id.to_owned()]);
            async move {
                let outcome = archive_unused(&state, ids, by).await;
                (outcome.archived, outcome.failed)
            }
        };
        let nothing = (vec![], vec![]);
        let by_setting = archive(&unused, ArchivedBy::Setting).await;
        assert_eq!(by_setting, nothing, "the default setting only marks");

        // Another process pins one in the file, which the Daemon hasn't read yet.
        crate::session::Storage::open_unwatched("test")?.update(|rows, _| {
            rows[1].pinned_at = Some(Timestamp::now());
            Ok(())
        })?;
        assert_eq!(archive(&pinned, ArchivedBy::User).await, nothing);

        let held = acquire_storage_flock(&get_profile_dir("test")?, STORAGE_LOCK_FILENAME)?;
        let waiting = tokio::spawn(archive(&opened, ArchivedBy::User));
        // Its save holds this lock by now and waits for the one held here.
        until(|| state.publication.try_read().is_err()).await?;
        drop(open_view(&state, &opened));
        drop(held);
        assert_eq!(waiting.await?, nothing);

        let archived = archive(&unused, ArchivedBy::User).await;
        assert_eq!(archived, (vec![unused], vec![]));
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

        // The Daemon has read the query once a connect returns with its hello.
        let endpoint = DaemonEndpoint::new(url, None, Source::Env);
        let preview = ws_connect_with(&endpoint, &id, 0, false).await?;
        assert_eq!(open(), None);
        // Opened and left at once is still a use, also when the preview goes with it.
        preview.set_opened(true);
        preview.set_opened(false);
        drop(preview);
        until(|| open() == Some(0)).await?;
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
