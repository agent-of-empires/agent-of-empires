//! Reaping sessions that have sat idle past their configured limit.

use std::sync::Arc;

use super::state::AppState;

/// How often the serve daemon evaluates plain tmux sessions for idle auto-stop.
pub(super) const SESSION_IDLE_REAP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Cap on concurrent `perform_stop` calls during one reap pass.
pub(super) const SESSION_IDLE_REAP_MAX_CONCURRENT: usize = 4;

/// Auto-stop plain (non-acp) tmux sessions that have been `Idle` past their per-profile
/// `session.auto_stop_idle_secs`. Gated to run at most once per
/// [`SESSION_IDLE_REAP_INTERVAL`].
pub(super) async fn reap_idle_sessions(
    state: &Arc<AppState>,
    last_reap: &mut Option<std::time::Instant>,
) {
    if last_reap.is_some_and(|t| t.elapsed() < SESSION_IDLE_REAP_INTERVAL) {
        return;
    }
    *last_reap = Some(std::time::Instant::now());

    // Live attach state.
    let attached = match tokio::task::spawn_blocking(crate::tmux::attached_session_names).await {
        Ok(Ok(set)) => set,
        _ => return,
    };

    let now = crate::time::Timestamp::now();
    let instances = { state.instances.read().await.clone() };

    // Resolve each distinct profile's threshold once, off the async runtime.
    let profiles: Vec<String> = instances
        .iter()
        .filter(|inst| !inst.is_structured())
        .map(|inst| inst.effective_profile())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let thresholds: std::collections::HashMap<String, u32> =
        tokio::task::spawn_blocking(move || {
            profiles
                .into_iter()
                .map(|p| {
                    let secs = crate::session::config::profile_config::resolve_config_or_warn(&p)
                        .session
                        .auto_stop_idle_secs;
                    (p, secs)
                })
                .collect()
        })
        .await
        .unwrap_or_default();

    let candidates =
        crate::session::idle_reap::idle_reap_candidates(&instances, now, &attached, |p| {
            thresholds.get(p).copied().unwrap_or(0)
        });

    let sem = Arc::new(tokio::sync::Semaphore::new(
        SESSION_IDLE_REAP_MAX_CONCURRENT,
    ));
    for cand in candidates {
        let sem = sem.clone();
        let file_watch = state.file_watch.clone();
        let push = state.push.clone();
        state.runtime.work.spawn("server.idle_reap", async move {
            let _permit = sem.acquire().await;
            let claim = {
                let cand = cand.clone();
                let push = push.clone();
                let file_watch = file_watch.clone();
                tokio::task::spawn_blocking(move || {
                    crate::session::idle_reap::claim_idle_stop(
                        &cand.profile,
                        file_watch,
                        &cand.session_id,
                        now,
                        cand.threshold_secs,
                        || {
                            if let Some(push) = &push {
                                push.expect_auto_stop(&cand.session_id);
                            }
                        },
                    )
                })
                .await
            };
            let instance = match claim {
                Ok(Ok(Some(instance))) => instance,
                // Not eligible anymore: stopped by someone else, or woken.
                Ok(Ok(None)) => return,
                _ => {
                    if let Some(push) = &push {
                        push.take_auto_stop(&cand.session_id);
                    }
                    return;
                }
            };
            let req = crate::session::stop::StopRequest {
                session_id: cand.session_id.clone(),
                instance,
            };
            let result =
                tokio::task::spawn_blocking(move || crate::session::stop::perform_stop(&req)).await;
            match result {
                Ok(r) if r.success => {
                    tracing::info!(
                        target: "server.idle_reap",
                        session = %cand.session_id,
                        profile = %cand.profile,
                        threshold_secs = cand.threshold_secs,
                        "auto-stopped idle tmux session",
                    );
                }
                _ => {
                    // The claim already persisted `Stopped`; a failed kill
                    // means tmux/container may still be alive, so flip to
                    // `Error` (matching the manual-stop failure path) instead
                    // of leaving a sticky-but-wrong `Stopped`.
                    let id = cand.session_id.clone();
                    let profile = cand.profile.clone();
                    let file_watch_for_storage = file_watch.clone();
                    let persisted = tokio::task::spawn_blocking(move || {
                        let storage =
                            crate::session::Storage::new(&profile, file_watch_for_storage)?;
                        storage.update(|instances, _groups| {
                            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                                inst.status = crate::session::Status::Error;
                            }
                            Ok(())
                        })
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result);
                    match persisted {
                        Ok(()) => tracing::warn!(
                            target: "server.idle_reap",
                            session = %cand.session_id,
                            "idle auto-stop kill failed; marked Error",
                        ),
                        Err(error) => tracing::error!(
                            target: "server.idle_reap",
                            session = %cand.session_id,
                            %error,
                            "failed to persist Error after idle-stop kill failure",
                        ),
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::push::PushState;
    use crate::server::test_support::{
        build_test_app_state_configured, drain_runtime_work_for_test,
        load_instances_from_disk_for_test, seed_instances_on_disk_for_test,
    };
    use crate::session::{Instance, Status};

    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_stop_this_pass_made_is_marked_for_push() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| c.session.auto_stop_idle_secs = 60).unwrap();
        let mut row = Instance::new("idle", "/tmp");
        row.source_profile = "default".into();
        row.status = Status::Idle;
        row.idle_entered_at =
            Some(crate::time::Timestamp::now() - crate::time::Duration::seconds(120));
        let id = row.id.clone();
        seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let app_dir = crate::session::get_app_dir().unwrap();
        let push = Arc::new(PushState::init(&app_dir).unwrap());
        let state = build_test_app_state_configured(vec![row], |state| {
            state.push = Some(push.clone());
        });

        // The second pass still reads Idle in memory and finds the row stopped on disk.
        for marked in [true, false] {
            reap_idle_sessions(&state, &mut None).await;
            drain_runtime_work_for_test(&state).await;
            let rows = load_instances_from_disk_for_test("default");
            assert_eq!(rows[0].status, Status::Stopped);
            assert_eq!(push.take_auto_stop(&id), marked);
        }
    }
}
