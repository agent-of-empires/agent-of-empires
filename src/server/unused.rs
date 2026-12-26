//! Finds the unused Sessions every Client marks and, when the setting says so, archives them.
//! `session::unused` has what a row alone can tell.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::state::AppState;
use crate::session::config::UnusedSessions;
use crate::session::unused::{ARCHIVE_AFTER, MARK_AFTER};
use crate::session::{Instance, SessionBucket};
use crate::time::{Duration, Timestamp};

const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The count of a Session something keeps restarts once it is this old: exact to an hour
/// without a write on every look.
const RESTART_AFTER: Duration = Duration::hours(1);

#[derive(Default)]
pub struct Unused {
    /// The unused Sessions of the last look, with the start of their count.
    found: Mutex<HashMap<String, Timestamp>>,
    /// Sessions a browser shows, or has shown since the last look.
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
        let shown = lock(&self.views).contains_key(&row.id);
        (!shown && row.unused_since(pinned) == Some(start)).then_some(start)
    }

    /// The Sessions shown since the last look; those still open stay for the next one.
    fn take_views(&self) -> HashSet<String> {
        let mut views = lock(&self.views);
        let shown = views.keys().cloned().collect();
        views.retain(|_, view| view.strong_count() > 0);
        shown
    }
}

/// Reading in a browser does not move `last_accessed_at`, so the view itself counts as use
/// while the returned guard lives.
pub(crate) fn open_view(state: &AppState, id: &str) -> Arc<()> {
    let view = {
        let mut views = lock(&state.unused.views);
        let view = views.get(id).and_then(Weak::upgrade).unwrap_or_default();
        views.insert(id.to_owned(), Arc::downgrade(&view));
        view
    };
    if lock(&state.unused.found).contains_key(id) {
        state.runtime.bump_projection();
        state.runtime.request_publish();
    }
    view
}

pub(crate) async fn watch(state: Arc<AppState>) {
    let mut every = tokio::time::interval(LOOK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = every.tick() => {}
            _ = state.unused.settings_changed.notified() => {}
            _ = state.shutdown.cancelled() => return,
        }
        match look(&state).await {
            Ok(due) if due.is_empty() => {}
            Ok(due) => {
                let (archived, failed) = super::api::sessions::archive_unused(&state, due).await;
                tracing::info!(target: "session.unused", ?archived, ?failed, "archived unused sessions");
            }
            Err(error) => {
                tracing::warn!(target: "session.unused", "looking for unused sessions failed: {error:#}");
            }
        }
    }
}

pub(crate) async fn setting() -> anyhow::Result<UnusedSessions> {
    let load = || crate::session::Config::load().map(|config| config.session.unused_sessions);
    tokio::task::spawn_blocking(load).await?
}

/// Updates the marks and returns the Sessions to archive now.
pub(crate) async fn look(state: &Arc<AppState>) -> anyhow::Result<Vec<String>> {
    let setting = setting().await?;
    let shown = state.unused.take_views();
    let found = match setting {
        UnusedSessions::Off => HashMap::new(),
        UnusedSessions::Mark | UnusedSessions::MarkAndArchive => find(state, &shown).await?,
    };
    let before = mark(state, &found).await?;
    if setting != UnusedSessions::MarkAndArchive {
        return Ok(Vec::new());
    }
    let now = Timestamp::now();
    // Found twice: after a restart of the Daemon, browsers need a moment to come back.
    let due = |(id, start): &(String, Timestamp)| {
        now - *start >= ARCHIVE_AFTER && before.get(id) == Some(start)
    };
    Ok(found.into_iter().filter(due).map(|(id, _)| id).collect())
}

/// Replaces the marks every Client shows and returns the ones before.
async fn mark(
    state: &Arc<AppState>,
    found: &HashMap<String, Timestamp>,
) -> anyhow::Result<HashMap<String, Timestamp>> {
    let before = std::mem::replace(&mut *lock(&state.unused.found), found.clone());
    if before != *found {
        state.runtime.bump_projection();
        state.runtime.publish(state).await?;
    }
    Ok(before)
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

async fn find(
    state: &Arc<AppState>,
    shown: &HashSet<String>,
) -> anyhow::Result<HashMap<String, Timestamp>> {
    let now = Timestamp::now();
    let rows: Vec<Instance> = {
        let rows = state.instances.read().await;
        let listed = |row: &&Instance| row.effective_bucket() == SessionBucket::Active;
        rows.iter().filter(listed).cloned().collect()
    };
    let old = |row: &Instance| now - row.unused_count_start() >= RESTART_AFTER;
    if !rows.iter().any(old) {
        return Ok(HashMap::new());
    }
    let hidden: HashSet<&str> = {
        let metadata = state.canonical_metadata.read().await;
        let hidden = |row: &&Instance| super::state::hidden_in(row, &metadata.profiles);
        let hidden = rows.iter().filter(hidden);
        hidden.map(|row| row.id.as_str()).collect()
    };
    let pinned = crate::session::pinned_workspaces(&rows);
    let busy = tokio::task::spawn_blocking(busy_terminals).await??;

    let mut found = HashMap::new();
    let mut kept: HashSet<&str> = HashSet::new();
    for row in rows.iter().filter(|row| old(row)) {
        let start = row.unused_count_start();
        if row.unused_since(&pinned).is_none()
            || shown.contains(&row.id)
            || hidden.contains(row.id.as_str())
            || crate::tmux::any_owned_live_pane(busy.iter().map(String::as_str), &row.id, |_| false)
            || row.is_structured() && has_work(state, &row.id).await
        {
            kept.insert(&row.id);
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
        while let Some(manager) = managers.get(id).filter(|_| !found.contains_key(id)) {
            if found.remove(*manager).is_none() {
                break;
            }
            id = manager;
            kept.insert(id);
        }
    }
    restart_counts(state, rows.iter().filter(|row| kept.contains(&*row.id))).await;
    Ok(found)
}

/// Without this, a Session kept for a week would be archived the minute it is no longer kept.
async fn restart_counts(state: &Arc<AppState>, rows: impl Iterator<Item = &Instance>) {
    let mut by_profile: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        let ids = by_profile.entry(row.source_profile.clone()).or_default();
        ids.insert(row.id.clone());
    }
    let _namespace = state.profile_namespace.read().await;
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

/// AoE's tmux sessions with a client attached, and side terminals not at their shell's prompt.
fn busy_terminals() -> anyhow::Result<HashSet<String>> {
    use crate::tmux::{utils::is_shell_command, SessionKind};
    let mut busy = crate::tmux::attached_session_names()?;
    let panes = crate::tmux::batch_pane_metadata()?;
    let running = panes.into_iter().filter(|(name, pane)| {
        let at_prompt = pane.pane_current_command.as_deref();
        SessionKind::of(name, pane.session_kind.as_deref()) != Some(SessionKind::Agent)
            && !pane.pane_dead
            && !at_prompt.is_some_and(is_shell_command)
    });
    busy.extend(running.map(|(name, _)| name));
    Ok(busy)
}

/// Whether the Agent still works in the background, or a prompt waits for a usage limit to reset.
async fn has_work(state: &AppState, id: &str) -> bool {
    use super::acp_reconciler::{holds_worker, query_store};
    if state.acp_supervisor.running_lease(id).is_some() && holds_worker(state, id).await {
        return true;
    }
    query_store(&state.acp_event_store, id, "usage limit", |store, id| {
        store.rate_limit_park(id)?.info?.resets_at
    })
    .await
    .flatten()
    .is_some_and(|resets_at| resets_at > Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support::{
        build_native_test_app_state, build_test_app_state, load_instances_from_disk_for_test,
    };

    #[tokio::test]
    #[serial_test::serial]
    async fn archives_only_what_nobody_uses_or_keeps() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::config::update_config(|config| {
            config.session.unused_sessions = UnusedSessions::MarkAndArchive;
        })?;
        let [unused, mut pinned, shown, manager, mut managed] =
            ["unused", "pinned", "shown", "manager", "managed"].map(|title| {
                let mut row = Instance::new(title, "/tmp");
                row.source_profile = "test".into();
                row.created_at = Timestamp::now() - Duration::days(10);
                row
            });
        pinned.pin();
        managed.status = crate::session::Status::Running;
        managed.parent_session_id = Some(manager.id.clone());
        let (id, shown_id) = (unused.id.clone(), shown.id.clone());
        let state =
            build_native_test_app_state(vec![unused, pinned, shown, manager, managed]).await;

        let view = open_view(&state, &shown_id);
        assert!(look(&state).await?.is_empty(), "not found twice yet");
        drop(view);
        assert_eq!(look(&state).await?, [id.clone()]);
        for row in load_instances_from_disk_for_test("test") {
            let restarted = row.unused_reset_at.is_some();
            assert_eq!(restarted, row.id != id, "count of {}", row.title);
        }

        let archive = super::super::api::sessions::archive_unused;
        let used = open_view(&state, &id);
        let (archived, failed) = archive(&state, vec![id.clone(), shown_id.clone()]).await;
        assert!(archived.is_empty() && failed.is_empty(), "both are used");
        drop(used);
        state.unused.take_views();
        let (archived, failed) = archive(&state, vec![id.clone(), shown_id]).await;
        assert_eq!((archived, failed), (vec![id], vec![]));
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_structured_stream_is_use_once_its_client_says_the_session_is_open(
    ) -> anyhow::Result<()> {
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

        let endpoint = DaemonEndpoint::new(url, None, Source::Env);
        let connect = |id| crate::acp::client::ws_connect_with(&endpoint, id, 0, false);
        let _preview = connect("preview").await?;
        let opened = connect("opened").await?;
        opened.mark_opened();
        let shown = async {
            loop {
                let shown = state.unused.take_views();
                if !shown.is_empty() {
                    return shown;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let shown = tokio::time::timeout(std::time::Duration::from_secs(10), shown).await?;
        assert_eq!(shown, HashSet::from(["opened".to_owned()]));
        Ok(())
    }
}
