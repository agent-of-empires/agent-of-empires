//! Sends the phone notifications plugins ask for through `ui.notify`.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Semaphore;

use super::push::{build_push_url, deliver_while, live_subscriptions, PushState, Subscription};
use super::push_send::{build_client, PushPayload, PUSH_TTL_SECS};
use super::state::WebWatch;
use super::AppState;
use crate::plugin::host_api::CAP_NOTIFICATIONS;
use crate::plugin::phone_push::{PhonePush, PushTarget};

/// How recently the user must have used aoe to see the message there instead.
const IN_USE_WINDOW: Duration = Duration::from_secs(30);

/// Sends at once. Apart from the Sessions' budget, so a busy plugin never holds up their pushes.
const SEND_CONCURRENCY: usize = 4;

/// What a device gets.
#[derive(Serialize)]
struct Message {
    #[serde(flatten)]
    payload: PushPayload,
    /// Sends finish in any order; the service worker drops one older than what the tag shows.
    seq: i64,
    /// False keeps the service worker from showing it as a toast in a focused window.
    toast: bool,
}

/// WebKit 18.4+ may show a payload with this marker itself and open its `navigate` URL, without running the
/// service worker. It is the only path the WebKit bug tracker reports as stable while a Home Screen app is
/// backgrounded (bugs 268797 and 263687 lose `notificationclick`, `openWindow` and `showNotification`'s
/// `navigate`). A registered worker can still receive the payload, which `readable()` converts back.
const DECLARATIVE_WEB_PUSH: u16 = 8030;

/// Carries the declarative fields and the legacy top-level ones, so an older worker still shows and opens it.
#[derive(Serialize)]
struct Declarative {
    web_push: u16,
    notification: DeclarativeNotification,
    title: String,
    body: String,
    url: String,
    tag: String,
    seq: i64,
    session_id: String,
    toast: bool,
}

#[derive(Serialize)]
struct DeclarativeNotification {
    title: String,
    body: String,
    navigate: String,
    tag: String,
    renotify: bool,
    data: DeclarativeData,
}

/// What the service worker would otherwise read from the top level, for the engines that still deliver a
/// declarative payload to JavaScript.
#[derive(Serialize)]
struct DeclarativeData {
    seq: i64,
    session_id: String,
    toast: bool,
}

/// The link with the push's seq, so a second tap loads it again. Mirrors `tapUrl` in `web/public/sw.js`.
fn tap_url(url: &str, seq: i64) -> String {
    format!("{url}&push={seq}")
}

/// The push body for one device. Apple opens a plugin link itself; every other case keeps the worker's path.
fn body(sub: &Subscription, message: &Message) -> serde_json::Value {
    let payload = &message.payload;
    if payload.kind.as_deref() == Some("clear") {
        return serde_json::to_value(message).expect("a message serializes");
    }
    let declarative =
        crate::server::push::is_apple_endpoint(&sub.endpoint) && payload.url.contains("?link=");
    if !declarative {
        return serde_json::to_value(message).expect("a message serializes");
    }
    serde_json::to_value(Declarative {
        web_push: DECLARATIVE_WEB_PUSH,
        notification: DeclarativeNotification {
            title: payload.title.clone(),
            body: payload.body.clone(),
            navigate: tap_url(&payload.url, message.seq),
            tag: payload.tag.clone(),
            renotify: true,
            data: DeclarativeData {
                seq: message.seq,
                session_id: payload.session_id.clone(),
                toast: message.toast,
            },
        },
        title: payload.title.clone(),
        body: payload.body.clone(),
        url: payload.url.clone(),
        tag: payload.tag.clone(),
        seq: message.seq,
        session_id: payload.session_id.clone(),
        toast: message.toast,
    })
    .expect("a declarative message serializes")
}

/// Larger than `last` even if the clock went back, and than any number before a restart.
fn next_seq(last: i64) -> i64 {
    crate::time::Timestamp::now().as_millis().max(last + 1)
}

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
        let browsers = Arc::new(Semaphore::new(SEND_CONCURRENCY));
        // The phone app's second try waits a few seconds, which must not hold up the browsers.
        let phones = Arc::new(Semaphore::new(SEND_CONCURRENCY));
        let mut seq = 0;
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
            seq = next_seq(seq);
            for message in messages(&state, &push, &request, seq).await {
                let to_app = super::push_expo::token(&message.0.endpoint).is_some();
                let limit = if to_app { &phones } else { &browsers }.clone();
                let (push, client) = (push.clone(), client.clone());
                let (app, request) = (state.clone(), request.clone());
                state.runtime.work.spawn("server.plugin_push", async move {
                    send(&app, &push, &client, &limit, &request, &message).await;
                });
            }
        }
    });
}

async fn send(
    state: &AppState,
    push: &PushState,
    client: &reqwest::Client,
    limit: &Semaphore,
    request: &PhonePush,
    (sub, message): &(Subscription, Message),
) {
    let Ok(_permit) = limit.acquire().await else {
        return;
    };
    // Only now: what holds it back may have come up while this waited.
    if let Some(reason) = held_back(state, request).await {
        tracing::debug!(target: "push.plugin", plugin = %request.plugin_id, "not sent: {reason}");
        return;
    }
    let body = body(sub, message);
    let outcome = deliver_while(
        push,
        &state.login_manager,
        client,
        sub,
        &body,
        PUSH_TTL_SECS,
        async { held_back(state, request).await.is_none() },
    )
    .await;
    if request.clear && outcome == crate::server::push_send::SendOutcome::Delivered {
        push.count_silent(&sub.endpoint, false);
    }
}

/// One message per subscribed device.
async fn messages(
    state: &AppState,
    push: &PushState,
    request: &PhonePush,
    seq: i64,
) -> Vec<(Subscription, Message)> {
    if request.clear {
        return clear_messages(state, push, request, seq).await;
    }
    notify_messages(state, push, request, seq).await
}

/// Build the retraction messages for a clear request: all subscribers, Apple excluded.
async fn clear_messages(
    state: &AppState,
    push: &PushState,
    request: &PhonePush,
    seq: i64,
) -> Vec<(Subscription, Message)> {
    // For a message to the phone app that waits for its second try.
    push.take_shown(&request.tag, seq);
    let session_id = request.session_id.clone().unwrap_or_default();
    let subs = live_subscriptions(push, &state.login_manager, push.store.snapshot().await).await;
    subs.into_iter()
        .filter(crate::server::push::accepts_silent_push)
        .map(|sub| {
            let payload = PushPayload {
                kind: Some("clear".to_string()),
                title: String::new(),
                body: String::new(),
                url: String::new(),
                tag: request.tag.clone(),
                session_id: session_id.clone(),
            };
            (
                sub,
                Message {
                    payload,
                    seq,
                    toast: request.toast,
                },
            )
        })
        .collect()
}

/// Build the notification messages for an ordinary push request.
async fn notify_messages(
    state: &AppState,
    push: &PushState,
    request: &PhonePush,
    seq: i64,
) -> Vec<(Subscription, Message)> {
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
    let subs = if session_id.is_empty() {
        live_subscriptions(push, &state.login_manager, push.store.snapshot().await).await
    } else {
        crate::server::push::subscriptions_for_session(state, push).await
    };
    subs.into_iter()
        .filter_map(|sub| {
            let url = build_push_url(&sub, &path)?;
            let payload = PushPayload {
                kind: None,
                title: title.clone(),
                body: request.body.clone(),
                url,
                tag: request.tag.clone(),
                session_id: session_id.clone(),
            };
            let toast = request.toast;
            Some((
                sub,
                Message {
                    payload,
                    seq,
                    toast,
                },
            ))
        })
        .collect()
}

/// Why `request` stays in aoe, if it does.
async fn held_back(state: &AppState, request: &PhonePush) -> Option<&'static str> {
    // Every plugin view is refused here, also to a device that subscribed before the mode was on.
    if state.cityhall_mode {
        return Some("CityHall mode shows no plugins");
    }
    // Retractions of a previously shown alert must still go through, even when
    // notifications are off, the session is hidden, or the plugin is muted, so
    // the alert does not stay on the device.
    if request.clear {
        return None;
    }
    if !state.web_config.notifications_enabled {
        return Some("notifications are off");
    }
    let session = match &request.target {
        PushTarget::Session(id) => Some(id.as_str()),
        PushTarget::Page(_) | PushTarget::Dashboard => None,
    };
    let toast = request.toast;
    let watch = state.web_watch_within(IN_USE_WINDOW);
    if toast && (watch == WebWatch::Everything || session.is_some_and(|id| watch.covers(id))) {
        return Some("the web dashboard is active");
    }
    if let Some(id) = request.session_id.as_deref() {
        if state.session_hidden(id).await {
            return Some("the session is hidden");
        }
    }
    let plugin_id = request.plugin_id.clone();
    tokio::task::spawn_blocking(move || {
        if toast && crate::session::is_tui_active(IN_USE_WINDOW) {
            return Some("the TUI is active");
        }
        let may_notify = crate::plugin::registry().get(&plugin_id).is_some_and(|p| {
            let mut capabilities = p.manifest.capabilities.iter();
            p.active() && capabilities.any(|c| c.as_str() == CAP_NOTIFICATIONS)
        });
        if !may_notify {
            return Some("the plugin may not notify");
        }
        // Read per send, so silencing a plugin applies at once.
        match crate::session::Config::load() {
            Ok(config) if config.web.notify_muted_plugins.contains(&plugin_id) => {
                Some("the user silenced this plugin")
            }
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(target: "push.plugin", "config.toml can't be read: {e:#}");
                Some("the silenced plugins are unknown")
            }
        }
    })
    .await
    .unwrap_or(Some("the check failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::login::LoginManager;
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

    fn sub(endpoint: &str) -> Subscription {
        Subscription {
            endpoint: endpoint.into(),
            p256dh: "pk".into(),
            auth: "auth".into(),
            owner_token_hash: [1; 32],
            user_agent: "UA".into(),
            created_at: crate::time::Timestamp::now(),
            generation: 0,
            origin: "https://aoe.example".into(),
            login: None,
            registration: "reg-1".into(),
            client: None,
            silent: None,
        }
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
                login: None,
                registration: "reg-1".into(),
                client: None,
                silent: None,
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
            let sent = messages(&state, &push, &request, 7).await;
            assert_eq!(sent.len(), 1, "{path}");
            let payload = &sent[0].1.payload;
            assert_eq!(payload.url, format!("https://aoe.example{path}"));
            assert_eq!(payload.session_id, session_id);
            assert_eq!(payload.tag, "plugin:acme.desks:c-1");
            assert_eq!(
                (payload.title.as_str(), payload.body.as_str()),
                ("Desks: Ship it?", "Two checks.")
            );
            // The service worker reads both at the top level.
            let sent = serde_json::to_value(&sent[0].1).unwrap();
            assert_eq!(sent["seq"], 7);
            assert_eq!(sent["url"], payload.url);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_apple_device_gets_a_plugin_link_as_declarative_web_push() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        install("[]");
        let (_, message) = messages(&state, &push, &page(), 7).await.remove(0);

        let value = body(&sub("https://web.push.apple.com/Q"), &message);
        assert_eq!(value["web_push"], DECLARATIVE_WEB_PUSH);
        assert_eq!(
            value["notification"]["navigate"],
            "https://aoe.example/plugins/acme.desks/desk?link=c-1&push=7"
        );
        assert_eq!(value["notification"]["tag"], "plugin:acme.desks:c-1");
        // What the service worker needs if an engine still hands it the payload.
        assert_eq!(value["notification"]["data"]["seq"], 7);
        // Legacy top-level fields let an older worker show the message and open the link.
        assert_eq!(value["title"], "Desks: Ship it?");
        assert_eq!(value["body"], "Two checks.");
        assert_eq!(
            value["url"],
            "https://aoe.example/plugins/acme.desks/desk?link=c-1"
        );
        assert_eq!(value["tag"], "plugin:acme.desks:c-1");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["session_id"], "");
        assert_eq!(value["toast"], true);

        // Anything else keeps the payload the service worker already handles.
        let legacy = body(&sub("https://fcm.googleapis.com/fcm/send/x"), &message);
        assert_eq!(
            legacy["url"],
            "https://aoe.example/plugins/acme.desks/desk?link=c-1"
        );
        assert_eq!(legacy["seq"], 7);
        assert!(legacy.get("web_push").is_none());
        let dashboard = messages(&state, &push, &request(PushTarget::Dashboard), 8)
            .await
            .remove(0)
            .1;
        assert!(body(&sub("https://web.push.apple.com/Q"), &dashboard)
            .get("web_push")
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_clear_reaches_every_non_apple_subscriber() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        push.store
            .upsert(sub("https://web.push.apple.com/Q"))
            .await
            .unwrap();
        install(r#"["notifications"]"#);
        let clear = PhonePush {
            clear: true,
            toast: false,
            ..page()
        };
        let sent = messages(&state, &push, &clear, 7).await;
        // The Apple endpoint is excluded from silent retracts.
        assert_eq!(sent.len(), 1);
        assert_ne!(sent[0].0.endpoint, "https://web.push.apple.com/Q");
        assert_eq!(sent[0].1.payload.kind.as_deref(), Some("clear"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_device_whose_login_ended_gets_no_message_and_no_retraction() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _guard = isolate_app_dir();
        install(r#"["notifications"]"#);
        let push = PushState::init(&crate::session::get_app_dir().unwrap()).unwrap();
        let state = build_test_app_state_configured(Vec::new(), |state| {
            state.login_manager = Arc::new(LoginManager::new(Some("example")));
        });
        let logins = &state.login_manager;
        let login = logins.create_session(&[1; 32], "203.0.113.7", "UA").await;
        let mut device = sub("https://push.example/a");
        device.login = Some(crate::server::push::login_binding(&login));
        push.store.upsert(device.clone()).await.unwrap();
        let clear = PhonePush {
            clear: true,
            ..page()
        };
        assert_eq!(messages(&state, &push, &clear, 7).await.len(), 1);
        let waiting = messages(&state, &push, &page(), 7).await.remove(0);
        assert_eq!(held_back(&state, &page()).await, None);

        logins.invalidate_session(&login).await;
        let (client, limit) = (build_client().unwrap(), Semaphore::new(1));
        send(&state, &push, &client, &limit, &page(), &waiting).await;
        assert_eq!(push.store.delivery(&device.endpoint), None);
        for request in [page(), clear] {
            // The first look removes the device.
            push.store.upsert(device.clone()).await.unwrap();
            assert!(messages(&state, &push, &request, 8).await.is_empty());
        }
    }

    #[test]
    fn a_later_message_has_a_larger_seq() {
        let now = crate::time::Timestamp::now().as_millis();
        assert!(
            next_seq(0) >= now,
            "a restarted Daemon goes on above its old numbers"
        );
        assert_eq!(next_seq(now + 60_000), now + 60_001, "the clock went back");
    }

    /// The device's key is no key, so a send ends as failed before it reaches the network.
    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_sends_and_session_sends_do_not_wait_for_each_other() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        install(r#"["notifications"]"#);
        let message = messages(&state, &push, &page(), 1).await.remove(0);
        let sessions = crate::server::push::SEND_CONCURRENCY as u32;
        let _busy = push.send_semaphore.acquire_many(sessions).await.unwrap();
        let client = build_client().unwrap();
        let limit = Semaphore::new(1);
        tokio::time::timeout(
            Duration::from_secs(10),
            send(&state, &push, &client, &limit, &page(), &message),
        )
        .await
        .expect("a plugin's send waited for the Sessions' budget");
        assert!(push.store.delivery(&message.0.endpoint).is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn what_changes_while_a_send_waits_still_holds_it_back() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, _) = daemon().await;
        let client = build_client().unwrap();
        let changes: [(&str, fn()); 4] = [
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
            ("the TUI is in use", crate::session::write_tui_activity),
        ];
        for (case, change) in changes {
            crate::session::update_config(|c| c.web.notify_muted_plugins.clear()).unwrap();
            install(r#"["notifications"]"#);
            assert_eq!(held_back(&state, &page()).await, None, "before: {case}");
            let message = messages(&state, &push, &page(), 1).await.remove(0);
            let (limit, request) = (Semaphore::new(0), page());
            tokio::join!(
                send(&state, &push, &client, &limit, &request, &message),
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
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, _, id) = daemon().await;
        install(r#"["notifications"]"#);
        let state = &state;
        let sent = |request: PhonePush| async move { held_back(state, &request).await.is_none() };

        window(state, Some(id.as_str()));
        assert!(sent(page()).await, "that window shows only its Session");
        assert!(!sent(request(PushTarget::Session(id.clone()))).await);
        window(state, None);
        assert!(!sent(page()).await);

        state.web_presence.lock().unwrap().clear();
        assert!(sent(page()).await);
        crate::session::write_tui_activity();
        assert!(!sent(page()).await, "the TUI is in use");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_message_without_a_toast_is_sent_while_aoe_is_in_use() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, push, id) = daemon().await;
        install(r#"["notifications"]"#);
        window(&state, None);
        crate::session::write_tui_activity();
        for target in [
            page().target,
            PushTarget::Session(id),
            PushTarget::Dashboard,
        ] {
            let toast = request(target);
            let silent = PhonePush {
                toast: false,
                ..toast.clone()
            };
            assert!(held_back(&state, &toast).await.is_some(), "{toast:?}");
            assert_eq!(held_back(&state, &silent).await, None, "{silent:?}");
            for request in [toast, silent] {
                let (_, message) = messages(&state, &push, &request, 1).await.remove(0);
                let sent = serde_json::to_value(&message).unwrap();
                assert_eq!(sent["toast"], request.toast);
            }
        }

        crate::session::update_config(|c| c.web.notify_muted_plugins = vec!["acme.desks".into()])
            .unwrap();
        let silent = PhonePush {
            toast: false,
            ..page()
        };
        assert!(held_back(&state, &silent).await.is_some(), "silenced");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_switches_cityhall_and_a_hidden_session_hold_a_notification_back() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (_guard, state, _, id) = daemon().await;
        install(r#"["notifications"]"#);
        let mute = |id: &'static str| {
            crate::session::update_config(|c| c.web.notify_muted_plugins = vec![id.into()]).unwrap()
        };
        mute("acme.other");
        assert_eq!(held_back(&state, &page()).await, None);
        mute("acme.desks");
        assert!(held_back(&state, &page()).await.is_some());
        mute("acme.other");

        // A message about a hidden Session stays back, whatever a tap opens and with no toast.
        let about = PhonePush {
            toast: false,
            session_id: Some(id),
            ..page()
        };
        assert_eq!(held_back(&state, &about).await, None);
        state.instances.write().await[0].hide();
        assert!(held_back(&state, &about).await.is_some());

        let modes: [(&str, fn(&mut AppState)); 2] = [
            ("off for all", |s| {
                s.web_config.notifications_enabled = false
            }),
            ("CityHall", |s| s.cityhall_mode = true),
        ];
        for (case, configure) in modes {
            let state = build_test_app_state_configured(Vec::new(), configure);
            assert!(held_back(&state, &page()).await.is_some(), "{case}");
        }
    }
}
