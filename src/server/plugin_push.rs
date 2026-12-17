//! Sends the phone notifications plugins ask for through `ui.notify`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Semaphore;

use super::push::{build_push_url, deliver, PushState, Subscription};
use super::push_send::{build_client, PushPayload, PUSH_TTL_SECS};
use super::state::WebWatch;
use super::AppState;
use crate::plugin::host_api::CAP_NOTIFICATIONS;
use crate::plugin::phone_push::{PhonePush, PushTarget};

/// How recently the user must have used aoe to see the message there instead.
const IN_USE_WINDOW: Duration = Duration::from_secs(30);

/// Sends at once. Apart from the Sessions' budget, so a busy plugin never holds up their pushes.
const SEND_CONCURRENCY: usize = 4;

pub(crate) fn spawn_consumer(state: Arc<AppState>) {
    let (Some(host), Some(push)) = (state.plugin_host.as_ref(), state.push.clone()) else {
        return;
    };
    let mut requests = host.phone_pushes();
    let work = state.runtime.work.clone();
    work.spawn("server.plugin_push_consumer", async move {
        let client = match build_client() {
            Ok(client) => client,
            Err(e) => {
                tracing::error!(target: "push.plugin", "failed to build reqwest client: {e}");
                return;
            }
        };
        let limit = Arc::new(Semaphore::new(SEND_CONCURRENCY));
        loop {
            let request = tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                request = requests.recv() => request,
            };
            let request = match request {
                Ok(request) => request,
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(target: "push.plugin", missed, "sender fell behind, notifications lost");
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            for message in messages(&state, &push, &request).await {
                let (push, client, limit) = (push.clone(), client.clone(), limit.clone());
                let plugin_id = request.plugin_id.clone();
                state.runtime.work.spawn("server.plugin_push", async move {
                    send(&push, &client, &limit, &plugin_id, &message).await;
                });
            }
        }
    });
}

async fn send(
    push: &PushState,
    client: &reqwest::Client,
    limit: &Semaphore,
    plugin_id: &str,
    (sub, payload): &(Subscription, PushPayload),
) {
    let Ok(_permit) = limit.acquire().await else {
        return;
    };
    // The plugin may have been silenced, turned off, removed or replaced while this waited.
    let id = plugin_id.to_string();
    let refused = tokio::task::spawn_blocking(move || {
        let may_notify = crate::plugin::registry().get(&id).is_some_and(|p| {
            let mut capabilities = p.manifest.capabilities.iter();
            p.active() && capabilities.any(|c| c.as_str() == CAP_NOTIFICATIONS)
        });
        if may_notify {
            silenced(&id)
        } else {
            Some("the plugin may not notify")
        }
    })
    .await
    .unwrap_or(Some("the check failed"));
    if let Some(reason) = refused {
        tracing::debug!(target: "push.plugin", plugin = %plugin_id, "not sent: {reason}");
        return;
    }
    deliver(push, client, sub, payload, PUSH_TTL_SECS).await;
}

/// One message per subscribed device, or none when `request` must not leave aoe.
async fn messages(
    state: &AppState,
    push: &PushState,
    request: &PhonePush,
) -> Vec<(Subscription, PushPayload)> {
    if let Some(reason) = held_back(state, request).await {
        tracing::debug!(target: "push.plugin", plugin = %request.plugin_id, "not sent: {reason}");
        return Vec::new();
    }
    let dashboard = ("/".to_string(), String::new());
    let (path, session_id) = match &request.target {
        PushTarget::Page(path) => (path.clone(), String::new()),
        PushTarget::Session(id) => {
            // The plugin chose the id, so only one that exists becomes a path.
            let instances = state.instances.read().await;
            if instances.iter().any(|i| i.id == *id) {
                (format!("/session/{id}"), id.clone())
            } else {
                dashboard
            }
        }
        PushTarget::Dashboard => dashboard,
    };
    let registry = crate::plugin::registry();
    let name = registry
        .get(&request.plugin_id)
        .map_or(request.plugin_id.as_str(), |p| p.manifest.name.as_str());
    let title = request.device_title(name);
    push.store
        .snapshot()
        .await
        .into_iter()
        .filter_map(|sub| {
            let payload = PushPayload {
                title: title.clone(),
                body: request.body.clone(),
                url: build_push_url(&sub, &path)?,
                tag: request.tag.clone(),
                session_id: session_id.clone(),
            };
            Some((sub, payload))
        })
        .collect()
}

/// Why `request` stays in aoe, if it does.
async fn held_back(state: &AppState, request: &PhonePush) -> Option<&'static str> {
    // Every plugin view is refused here, also to a device that subscribed before the mode was on.
    if state.cityhall_mode {
        return Some("CityHall mode shows no plugins");
    }
    if !state.web_config.notifications_enabled {
        return Some("notifications are off");
    }
    let session = match &request.target {
        PushTarget::Session(id) => Some(id.as_str()),
        PushTarget::Page(_) | PushTarget::Dashboard => None,
    };
    let watch = state.web_watch_within(IN_USE_WINDOW);
    if watch == WebWatch::Everything || session.is_some_and(|id| watch.covers(id)) {
        return Some("the web dashboard is active");
    }
    let plugin_id = request.plugin_id.clone();
    tokio::task::spawn_blocking(move || {
        if crate::session::is_tui_active(IN_USE_WINDOW) {
            return Some("the TUI is active");
        }
        silenced(&plugin_id)
    })
    .await
    .unwrap_or(Some("the check failed"))
}

/// Whether the user silenced the plugin, read from disk so that the switch applies at once.
fn silenced(plugin_id: &str) -> Option<&'static str> {
    match crate::session::Config::load() {
        Ok(config) => {
            let mut muted = config.web.notify_muted_plugins.iter();
            muted
                .any(|id| id == plugin_id)
                .then_some("the user silenced this plugin")
        }
        Err(e) => {
            tracing::warn!(target: "push.plugin", "config.toml can't be read: {e:#}");
            Some("the silenced plugins are unknown")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::state::WebPresenceKey;
    use crate::server::test_support::{build_test_app_state, build_test_app_state_configured};
    use crate::session::test_support::{isolate_app_dir, AppDirGuard};
    use crate::session::Instance;

    fn request(target: PushTarget) -> PhonePush {
        PhonePush::new("acme.desks", "c-1", "Ship it?", Some("Two checks."), target)
    }

    fn page() -> PhonePush {
        request(PushTarget::Page("/plugins/acme.desks/desk?link=c-1".into()))
    }

    fn window(state: &AppState, focus: Option<&str>) {
        let key = WebPresenceKey {
            client: [1; 32],
            window: "w".into(),
        };
        state.set_web_presence(key, true, focus.map(str::to_string));
    }

    /// Bind `ReloadRegistryOnDrop` before the caller's `daemon()`.
    fn install(capabilities: &str) {
        crate::session::test_support::install_agent_plugin(
            "acme.desks",
            &format!(
                "id = \"acme.desks\"\nname = \"Desks\"\nversion = \"1.0.0\"\napi_version = 1\n\
                 capabilities = {capabilities}\n"
            ),
        );
    }

    /// A Daemon with one subscribed device and one Session.
    async fn daemon() -> (AppDirGuard, Arc<AppState>, PushState, String) {
        let guard = isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        let push = PushState::init(&app_dir).unwrap();
        push.store
            .upsert(Subscription {
                endpoint: "https://push.example/a".into(),
                p256dh: "pk".into(),
                auth: "auth".into(),
                owner_token_hash: [1; 32],
                user_agent: "UA".into(),
                created_at: crate::time::Timestamp::now(),
                generation: 0,
                origin: "https://aoe.example".into(),
            })
            .await
            .unwrap();
        let session = Instance::new("Build", "/tmp");
        let id = session.id.clone();
        let state = build_test_app_state(vec![session]);
        (guard, state, push, id)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_notification_names_its_plugin_and_opens_what_it_is_about() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, id) = daemon().await;
        install("[]");
        let cases = [
            (page(), "/plugins/acme.desks/desk?link=c-1".to_string(), ""),
            (
                request(PushTarget::Session(id.clone())),
                format!("/session/{id}"),
                id.as_str(),
            ),
            (request(PushTarget::Session("../x".into())), "/".into(), ""),
            (request(PushTarget::Dashboard), "/".into(), ""),
        ];
        for (request, path, session_id) in cases {
            let sent = messages(&state, &push, &request).await;
            assert_eq!(sent.len(), 1, "{path}");
            let payload = &sent[0].1;
            assert_eq!(payload.url, format!("https://aoe.example{path}"));
            assert_eq!(payload.session_id, session_id);
            assert_eq!(payload.tag, "plugin:acme.desks:c-1");
            assert_eq!(
                (payload.title.as_str(), payload.body.as_str()),
                ("Desks: Ship it?", "Two checks.")
            );
        }
    }

    /// The device's key is no key, so a send ends as failed before it reaches the network.
    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_sends_and_session_sends_do_not_wait_for_each_other() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        install(r#"["notifications"]"#);
        let message = messages(&state, &push, &page()).await.remove(0);
        let sessions = crate::server::push::SEND_CONCURRENCY as u32;
        let _busy = push.send_semaphore.acquire_many(sessions).await.unwrap();
        let client = build_client().unwrap();
        let limit = Semaphore::new(1);
        tokio::time::timeout(
            Duration::from_secs(10),
            send(&push, &client, &limit, "acme.desks", &message),
        )
        .await
        .expect("a plugin's send waited for the Sessions' budget");
        assert!(push.store.delivery(&message.0.endpoint).is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_plugin_that_lost_its_say_while_a_send_waited_sends_nothing() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        let client = build_client().unwrap();
        let changes: [(&str, fn()); 3] = [
            ("turned off", || {
                crate::session::update_config(|c| {
                    c.plugins.get_mut("acme.desks").unwrap().enabled = false
                })
                .unwrap();
                crate::plugin::reload_registry();
            }),
            ("replaced by one without the permission", || install("[]")),
            ("silenced", || {
                crate::session::update_config(|c| {
                    c.web.notify_muted_plugins = vec!["acme.desks".into()]
                })
                .unwrap()
            }),
        ];
        for (case, change) in changes {
            install(r#"["notifications"]"#);
            let message = messages(&state, &push, &page()).await.remove(0);
            let limit = Semaphore::new(0);
            tokio::join!(
                send(&push, &client, &limit, "acme.desks", &message),
                async {
                    change();
                    limit.add_permits(1);
                }
            );
            assert_eq!(push.store.delivery(&message.0.endpoint), None, "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn nothing_is_sent_while_aoe_is_in_use() {
        let (_guard, state, push, id) = daemon().await;
        let (state, push) = (&state, &push);
        let sent = |request: PhonePush| async move { messages(state, push, &request).await.len() };

        window(state, Some(id.as_str()));
        assert_eq!(sent(page()).await, 1, "that window shows only its Session");
        assert_eq!(sent(request(PushTarget::Session(id.clone()))).await, 0);
        window(state, None);
        assert_eq!(sent(page()).await, 0);

        state.web_presence.lock().unwrap().clear();
        assert_eq!(sent(page()).await, 1);
        crate::session::write_tui_activity();
        assert_eq!(sent(page()).await, 0, "the TUI is in use");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_switches_and_cityhall_hold_a_notification_back() {
        let (_guard, state, push, _) = daemon().await;
        let mute = |id: &'static str| {
            crate::session::update_config(|c| c.web.notify_muted_plugins = vec![id.into()]).unwrap()
        };
        mute("acme.other");
        assert_eq!(messages(&state, &push, &page()).await.len(), 1);
        mute("acme.desks");
        assert!(messages(&state, &push, &page()).await.is_empty());
        mute("acme.other");

        let modes: [(&str, fn(&mut AppState)); 2] = [
            ("off for all", |s| {
                s.web_config.notifications_enabled = false
            }),
            ("CityHall", |s| s.cityhall_mode = true),
        ];
        for (case, configure) in modes {
            let state = build_test_app_state_configured(Vec::new(), configure);
            assert!(messages(&state, &push, &page()).await.is_empty(), "{case}");
        }
    }
}
