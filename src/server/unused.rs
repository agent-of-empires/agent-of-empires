//! Finds the unused Sessions, which the dashboard and the TUI mark, and archives them when the
//! setting says so. `session::unused` has what a row alone can tell.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::state::AppState;
use crate::session::config::UnusedSessions;
use crate::session::unused::{ARCHIVE_AFTER, MARK_AFTER};
use crate::session::{Instance, SessionBucket};
use crate::time::{Duration, Timestamp};

const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The count of a Session in use restarts once it is this old: exact to an hour without a write
/// on every look.
const RESTART_AFTER: Duration = Duration::hours(1);

#[derive(Default)]
pub struct Unused {
    /// The unused Sessions of the last look, with the start of their count.
    found: Mutex<HashMap<String, Timestamp>>,
    /// Sessions open in a browser or the TUI.
    views: Mutex<HashMap<String, Weak<()>>>,
    settings_changed: tokio::sync::Notify,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Unused {
    /// When an unused Session's count started. Any use since the last look clears it.
    pub(crate) fn since(&self, row: &Instance, pinned: &HashSet<String>) -> Option<Timestamp> {
        let start = *lock(&self.found).get(&row.id)?;
        (!self.is_open(&row.id) && row.unused_since(pinned) == Some(start)).then_some(start)
    }

    fn is_open(&self, id: &str) -> bool {
        let views = lock(&self.views);
        views.get(id).is_some_and(|view| view.strong_count() > 0)
    }
}

/// Reading does not move `last_accessed_at`, so opening a Session restarts its count, and it is
/// in use while the returned guard lives.
pub(crate) fn open_view(state: &Arc<AppState>, id: &str) -> Arc<()> {
    let view = {
        let mut views = lock(&state.unused.views);
        views.retain(|_, view| view.strong_count() > 0);
        let view = views.get(id).and_then(Weak::upgrade).unwrap_or_default();
        views.insert(id.to_owned(), Arc::downgrade(&view));
        view
    };
    if lock(&state.unused.found).remove(id).is_some() {
        state.runtime.bump_projection();
        state.runtime.request_publish();
    }
    if !state.read_only {
        let (task_state, id, open) = (state.clone(), id.to_owned(), view.clone());
        state.runtime.work.spawn("server.unused_open", async move {
            restart_counts(&task_state, HashSet::from([id])).await;
            // Until the restart is saved, the Session counts as open.
            drop(open);
        });
    }
    view
}

pub(crate) async fn watch(state: Arc<AppState>) {
    let mut every = tokio::time::interval(LOOK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await;
    // Not at the start: the Daemon has to see what runs first, and browsers to come back.
    let mut archives = false;
    loop {
        match look(&state).await {
            Ok(due) if archives && !due.is_empty() => {
                let (archived, failed) =
                    super::api::sessions::archive_unused(&state, due, true).await;
                tracing::info!(target: "session.unused", ?archived, ?failed, "archived unused sessions");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(target: "session.unused", "looking for unused sessions failed: {error:#}");
            }
        }
        archives = tokio::select! {
            _ = every.tick() => true,
            _ = state.unused.settings_changed.notified() => false,
            _ = state.shutdown.cancelled() => return,
        };
    }
}

pub(crate) async fn setting() -> anyhow::Result<UnusedSessions> {
    let load = || crate::session::Config::load().map(|config| config.session.unused_sessions);
    tokio::task::spawn_blocking(load).await?
}

/// Updates the marks and returns the Sessions the setting archives now.
pub(crate) async fn look(state: &Arc<AppState>) -> anyhow::Result<Vec<String>> {
    let setting = setting().await?;
    let found = match setting {
        UnusedSessions::Off => HashMap::new(),
        UnusedSessions::Mark | UnusedSessions::MarkAndArchive => find(state).await?,
    };
    mark(state, &found).await?;
    if setting != UnusedSessions::MarkAndArchive {
        return Ok(Vec::new());
    }
    let now = Timestamp::now();
    let due = |(id, start): (String, Timestamp)| (now - start >= ARCHIVE_AFTER).then_some(id);
    Ok(found.into_iter().filter_map(due).collect())
}

/// Archiving stops what runs in a Session, so each one gets a full check right before, and
/// `automatic` archiving ends as soon as the setting does.
pub(crate) async fn still_unused(
    state: &Arc<AppState>,
    id: &str,
    automatic: bool,
) -> anyhow::Result<bool> {
    if automatic && setting().await? != UnusedSessions::MarkAndArchive {
        return Ok(false);
    }
    Ok(find(state).await?.contains_key(id))
}

/// Replaces the marks in the Session list.
async fn mark(state: &Arc<AppState>, found: &HashMap<String, Timestamp>) -> anyhow::Result<()> {
    let before = std::mem::replace(&mut *lock(&state.unused.found), found.clone());
    if before != *found {
        state.runtime.bump_projection();
        state.runtime.publish(state).await?;
    }
    Ok(())
}

/// Off takes the marks away before its save is answered, so a Client that reads the list next
/// sees none. Any other setting waits for the look this starts.
pub(crate) async fn setting_saved(state: &Arc<AppState>, setting: UnusedSessions) {
    if setting == UnusedSessions::Off {
        if let Err(error) = mark(state, &HashMap::new()).await {
            tracing::warn!(target: "session.unused", "taking the marks away failed: {error:#}");
        }
    }
    state.unused.settings_changed.notify_one();
}

/// The unused Sessions with the start of their count. Restarts the count of those in use.
async fn find(state: &Arc<AppState>) -> anyhow::Result<HashMap<String, Timestamp>> {
    let now = Timestamp::now();
    let rows: Vec<Instance> = {
        let rows = state.instances.read().await;
        let listed = |row: &&Instance| row.effective_bucket() == SessionBucket::Active;
        rows.iter().filter(listed).cloned().collect()
    };
    let hidden: HashSet<&str> = {
        let metadata = state.canonical_metadata.read().await;
        let hidden = |row: &&Instance| super::state::hidden_in(row, &metadata.profiles);
        let hidden = rows.iter().filter(hidden);
        hidden.map(|row| row.id.as_str()).collect()
    };
    let pinned = crate::session::pinned_workspaces(&rows);
    let busy = tokio::task::spawn_blocking(crate::tmux::busy_session_names).await??;

    let mut found = HashMap::new();
    let mut in_use: HashSet<&str> = HashSet::new();
    for row in &rows {
        let start = row.unused_count_start();
        if now - start < RESTART_AFTER
            || row.unused_since(&pinned).is_none()
            || state.unused.is_open(&row.id)
            || hidden.contains(row.id.as_str())
            || crate::tmux::any_owned_live_pane(busy.iter().map(String::as_str), &row.id, |_| false)
            || row.is_structured() && has_work(state, row).await
        {
            in_use.insert(&row.id);
        } else if now - start >= MARK_AFTER {
            found.insert(row.id.clone(), start);
        }
    }
    // An archived manager takes no messages, so it stays while a Session it manages does.
    let managers: HashMap<&str, &str> = rows
        .iter()
        .filter_map(|row| Some((row.id.as_str(), row.parent_session_id.as_deref()?)))
        .collect();
    for row in &rows {
        let mut id = row.id.as_str();
        while let Some(&manager) = managers.get(id).filter(|_| !found.contains_key(id)) {
            let newly_used = in_use.contains(id) && in_use.insert(manager);
            if found.remove(manager).is_none() && !newly_used {
                break;
            }
            id = manager;
        }
    }
    restart_counts(state, in_use.into_iter().map(str::to_owned).collect()).await;
    Ok(found)
}

/// Without this, a Session kept for a week would be archived the minute it is no longer kept.
async fn restart_counts(state: &Arc<AppState>, ids: HashSet<String>) {
    let now = Timestamp::now();
    let _namespace = state.profile_namespace.read().await;
    let mut by_profile: HashMap<String, HashSet<String>> = HashMap::new();
    for row in state.instances.read().await.iter() {
        if ids.contains(&row.id) && now - row.unused_count_start() >= RESTART_AFTER {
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

/// Whether the Agent still works in the background, or a prompt waits for a usage limit to reset.
/// What can't be read counts as work.
async fn has_work(state: &AppState, row: &Instance) -> bool {
    use super::acp_reconciler::{holds_worker, query_store};
    use crate::acp::acp_client::{refine_from_status, Observation};
    if state.acp_supervisor.running_lease(&row.id).is_some() && holds_worker(state, &row.id).await {
        return true;
    }
    let profile = row.source_profile.clone();
    let waits = query_store(&state.acp_event_store, &row.id, "usage limit", move |store, id| {
        let park = store.rate_limit_park_checked(id)?;
        let Some(park) = park.filter(|park| !park.cap_reached) else {
            return anyhow::Ok(false);
        };
        let info = park.info.zip(Timestamp::from_millis(park.recorded_at_ms));
        let reset = info.and_then(|(info, recorded_at)| {
            refine_from_status(info, recorded_at, Observation::Recorded).resets_at
        });
        Ok(reset.is_some_and(|at| at > Timestamp::now())
            || crate::session::config::profile_config::resolve_config_or_warn(&profile)
                .acp
                .rate_limit_auto_resume)
    });
    waits.await.and_then(Result::ok).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::{
        build_native_test_app_state, build_test_app_state, load_instances_from_disk_for_test,
    };

    fn row(title: &str, days: i64) -> Instance {
        let mut row = Instance::new(title, "/tmp");
        row.source_profile = "test".into();
        row.created_at = Timestamp::now() - Duration::days(days);
        row
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn finds_only_what_nobody_uses_or_keeps() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.session.unused_sessions = UnusedSessions::MarkAndArchive;
        })?;
        let (due, marked, shown) = (row("due", 10), row("marked", 4), row("shown", 10));
        let (mut pinned, manager, mut managed) =
            (row("pinned", 10), row("manager", 2), row("managed", 10));
        pinned.pinned_at = Some(pinned.created_at);
        managed.status = crate::session::Status::Running;
        managed.parent_session_id = Some(manager.id.clone());
        let shown_id = shown.id.clone();
        let rows = vec![due, marked, shown, pinned, manager, managed];
        let state = build_native_test_app_state(rows).await;

        drop(open_view(&state, &shown_id));
        assert!(state.unused.is_open(&shown_id), "its restart is not saved yet");
        let due = look(&state).await?;
        for row in load_instances_from_disk_for_test("test") {
            let title = row.title.as_str();
            let unused = ["due", "marked"].contains(&title);
            let found = lock(&state.unused.found).contains_key(&row.id);
            assert_eq!(found, unused, "{title}");
            assert_eq!(due.contains(&row.id), title == "due", "{title}");
            assert_eq!(row.unused_reset_at.is_some(), !unused, "{title}");
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn checks_again_right_before_archiving() -> anyhow::Result<()> {
        use super::super::api::sessions::{archive_unused, commit_profile_update};
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let (unused, manager, mut managed) =
            (row("unused", 10), row("manager", 10), row("managed", 10));
        managed.status = crate::session::Status::Running;
        let (unused_id, manager_id) = (unused.id.clone(), manager.id.clone());
        let ids = vec![unused_id.clone(), manager_id.clone()];
        let state = build_native_test_app_state(vec![unused, manager, managed]).await;
        look(&state).await?;
        assert_eq!(lock(&state.unused.found).len(), ids.len());

        // Nothing on the manager's own row tells that it now manages a running Session.
        let manage = move |rows: &mut Vec<Instance>| {
            for row in rows.iter_mut().filter(|row| row.title == "managed") {
                row.parent_session_id = Some(manager_id.clone());
            }
        };
        let saved = commit_profile_update(&state, "test".into(), "manage", manage, None).await;
        assert!(saved.is_ok());
        // The default setting archives only on a click.
        let nothing = (vec![], vec![]);
        assert_eq!(archive_unused(&state, ids.clone(), true).await, nothing);
        let archived = archive_unused(&state, ids, false).await;
        assert_eq!(archived, (vec![unused_id], vec![]));
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_preview_is_use_only_while_its_client_says_it_is_open() -> anyhow::Result<()> {
        use crate::acp::client::{ws_connect, ws_connect_with};
        use crate::daemon::{DaemonEndpoint, Source};
        let _home = crate::session::test_support::isolate_app_dir();
        let state = build_test_app_state(Vec::new());
        let stream = axum::routing::get(crate::server::acp_ws::acp_ws);
        let app = axum::Router::new()
            .route("/sessions/{id}/acp/ws", stream)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let becomes = |open: bool| {
            let unused = &state.unused;
            let reached = async move {
                while unused.is_open("s") != open {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), reached)
        };

        // The Daemon has read the query once a connect returns with its hello.
        let endpoint = DaemonEndpoint::new(url, None, Source::Env);
        let preview = ws_connect_with(&endpoint, "s", 0, false).await?;
        assert!(!state.unused.is_open("s"));
        preview.set_opened(true);
        becomes(true).await?;
        preview.set_opened(false);
        becomes(false).await?;
        let _dashboard = ws_connect(&endpoint, "s", 0).await?;
        assert!(state.unused.is_open("s"));
        Ok(())
    }
}
